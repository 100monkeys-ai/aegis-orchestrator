//! The orchestrator's wire to the SEAL gateway (AEGIS ADR-132's Update (3),
//! H1 to H8), driven where production drives it: `invoke_tool_internal` on a
//! real `ToolInvocationService`, against a loopback gateway that records
//! every request it receives and answers as it is told.

use super::*;
use crate::application::connections_of_a_call_tests::{Change, TeamNow};
use crate::application::credential_service::{
    OAuthProviderConfig, OAuthProviderRegistry, StandardCredentialManagementService,
};
use crate::domain::agent::{Agent, AgentManifest, AgentStatus};
use crate::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialMetadata,
    CredentialProvider, CredentialScope, CredentialStatus, CredentialType, GrantTarget,
    OAuthPendingState, UserCredentialBinding,
};
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{Execution, ExecutionId, ExecutionInput, Iteration};
use crate::domain::repository::AgentVersion;
use crate::domain::secrets::{AccessContext, SecretPath};
use crate::domain::security_context::SecurityContext;
use crate::infrastructure::event_bus::DomainEvent;
use crate::infrastructure::repositories::InMemoryVolumeRepository;
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::seal_gateway_proto::gateway_invocation_service_server::{
    GatewayInvocationService as GrpcGatewayInvocationService, GatewayInvocationServiceServer,
};
use crate::infrastructure::seal_gateway_proto::{
    ApiOperation, CallApiOperationRequest as PbCallApiOperationRequest, CallApiOperationResponse,
    CredentialKind, DescribeApiRequest, DescribeApiResponse, ExploreApiRequest, ExploreApiResponse,
    InvokeCliRequest as PbInvokeCliRequest, InvokeCliResponse,
    InvokeToolRequest as PbInvokeToolRequest, InvokeToolResponse,
    InvokeWorkflowRequest as PbInvokeWorkflowRequest, InvokeWorkflowResponse,
    ListToolsRequest as PbListToolsRequest, ListToolsResponse, ToolSummary,
};
use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use crate::infrastructure::storage::LocalHostStorageProvider;
use async_trait::async_trait;
use futures::Stream;
use serde_json::json;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use tokio::sync::oneshot;

#[path = "answered_step_tests.rs"]
mod answered_step_tests;

#[path = "provider_api_tests.rs"]
mod provider_api_tests;

const CONTEXT: &str = "wire-test-context";
const USER: &str = "user-1";

// ---------------------------------------------------------------------------
// The loopback gateway
// ---------------------------------------------------------------------------

/// Every request the stub gateway received.
#[derive(Default)]
struct Received {
    lists: Vec<PbListToolsRequest>,
    workflows: Vec<PbInvokeWorkflowRequest>,
    clis: Vec<PbInvokeCliRequest>,
    tools: Vec<PbInvokeToolRequest>,
}

/// The REST API the stub stores, and the calls of its operations.
#[derive(Default)]
struct StubApi {
    provider: String,
    operations: Vec<ApiOperation>,
    /// What a call that only reads is answered; any other answers a 204.
    read: (u32, Option<String>),
    /// A provider that keeps its objects; it answers in place of `read`.
    keeper: Option<Keeper>,
    calls: Vec<PbCallApiOperationRequest>,
}

/// What a call of the stub's API is answered: the status and the JSON.
type Keeper = Arc<dyn Fn(&PbCallApiOperationRequest) -> (u32, Option<Value>) + Send + Sync>;

/// How the stub answers an invocation.
#[derive(Clone)]
enum Answer {
    /// The result JSON.
    Result(String),
    /// A refusal: the gRPC code, the `seal-refusal-code` (none: no metadata)
    /// and the message.
    Refuse(tonic::Code, Option<&'static str>, String),
}

/// A refusal of one person's own server: its `seal-refusal-code`, sentence
/// and, when given, `seal-retry-after` seconds.
type OwnRefusal = (&'static str, String, Option<u64>);

#[derive(Clone)]
struct StubGateway {
    /// The node-wide tools it lists.
    tools: Vec<ToolSummary>,
    answer: Answer,
    /// The `grounding_json` it writes beside an `InvokeTool` result (empty:
    /// none, as a gateway answers when the server's `initialize` carried no
    /// `_grounding`).
    grounding_json: String,
    /// Further tools a bound server lists when the listing carries the
    /// credential named by the key (AEGIS ADR-132 Update (13) S11d: two
    /// bindings' listings that differ).
    tools_for_credential: HashMap<String, Vec<String>>,
    /// When set, a listing that carries a bound server is recorded, this is
    /// notified, and the listing is never answered: a gateway whose
    /// enumeration of the person's remote servers outlasts the
    /// orchestrator's best-effort listing timeout.
    hang_bound_listings: Option<Arc<tokio::sync::Notify>>,
    /// When set, a listing of one person's own server (a bound server with a
    /// `server_url`) is recorded and refused with this `seal-refusal-code`
    /// and sentence, as the gateway answers R6: a server limiting requests.
    refuse_own_listings: Option<(&'static str, String)>,
    /// When set, a listing of one server the platform registers (a bound
    /// server with no `server_url`) is recorded and refused with this
    /// `seal-refusal-code` and sentence: GitHub's server failing, say.
    refuse_registered_listings: Option<(&'static str, String)>,
    /// Set at any time, shared by every clone: a listing of one person's own
    /// server is refused with this `seal-refusal-code`, sentence and, when
    /// given, `seal-retry-after` seconds; cleared, it is answered again.
    own_refusal_now: Arc<StdMutex<Option<OwnRefusal>>>,
    /// Set at any time, shared by every clone: a listing of one server the
    /// platform registers is refused with this `seal-refusal-code` and
    /// sentence; cleared, it is answered again.
    registered_refusal_now: Arc<StdMutex<Option<(&'static str, String)>>>,
    /// When set, a listing that carries a bound server is answered only
    /// after this long: a remote server that is slow to enumerate, inside
    /// the orchestrator's listing timeout.
    slow_bound_listings: Option<std::time::Duration>,
    /// Set at any time, shared by every clone: what `pull_request_read`
    /// answers, in place of `answer`.
    pull_request: Arc<StdMutex<Option<Value>>>,
    received: Arc<StdMutex<Received>>,
    api: Arc<StdMutex<StubApi>>,
}

impl StubGateway {
    fn new(tools: Vec<ToolSummary>, answer: Answer) -> Self {
        Self {
            tools,
            answer,
            grounding_json: String::new(),
            tools_for_credential: HashMap::new(),
            hang_bound_listings: None,
            refuse_own_listings: None,
            refuse_registered_listings: None,
            own_refusal_now: Arc::new(StdMutex::new(None)),
            registered_refusal_now: Arc::new(StdMutex::new(None)),
            slow_bound_listings: None,
            pull_request: Arc::new(StdMutex::new(None)),
            received: Arc::new(StdMutex::new(Received::default())),
            api: Arc::new(StdMutex::new(StubApi::default())),
        }
    }

    /// The same stub, never answering a listing that carries a bound
    /// server; `listed` is notified once each such listing is received.
    fn hanging_bound_listings(mut self, listed: Arc<tokio::sync::Notify>) -> Self {
        self.hang_bound_listings = Some(listed);
        self
    }

    /// The same stub, refusing every listing of one registered server with
    /// `code` and `message`, as the gateway answers when that server fails.
    fn refusing_registered_listings(mut self, code: &'static str, message: &str) -> Self {
        self.refuse_registered_listings = Some((code, message.to_string()));
        self
    }

    /// The same stub, refusing every listing of a person's own server with
    /// `code` and `message` (AEGIS ADR-137 R6).
    fn refusing_own_listings(mut self, code: &'static str, message: &str) -> Self {
        self.refuse_own_listings = Some((code, message.to_string()));
        self
    }

    /// From now on, every clone of this stub refuses a listing of a
    /// person's own server with `code`, `message` and, when given, the
    /// server's wait in `seal-retry-after`; `None` answers listings again.
    fn refuse_own_listings_now(&self, refusal: Option<(&'static str, &str, Option<u64>)>) {
        *self.own_refusal_now.lock().unwrap() =
            refusal.map(|(code, message, wait)| (code, message.to_string(), wait));
    }

    /// From now on, every clone of this stub refuses a listing of one
    /// registered server with `code` and `message`; `None` answers listings
    /// again.
    fn refuse_registered_listings_now(&self, refusal: Option<(&'static str, &str)>) {
        *self.registered_refusal_now.lock().unwrap() =
            refusal.map(|(code, message)| (code, message.to_string()));
    }

    /// The same stub, answering a listing that carries a bound server only
    /// after `delay`.
    fn slow_bound_listings(mut self, delay: std::time::Duration) -> Self {
        self.slow_bound_listings = Some(delay);
        self
    }

    /// The listings the stub received that carried a bound server.
    fn bound_listings(&self) -> usize {
        self.received
            .lock()
            .unwrap()
            .lists
            .iter()
            .filter(|list| !list.bound_servers.is_empty())
            .count()
    }

    /// The same stub, listing `tools` (each `<tool>`, under the bound
    /// server's name) as well when a bound server carries `credential`.
    fn with_tools_for(mut self, credential: &str, tools: &[&str]) -> Self {
        self.tools_for_credential.insert(
            credential.to_string(),
            tools.iter().map(|t| t.to_string()).collect(),
        );
        self
    }

    /// The same stub, writing `grounding_json` beside every `InvokeTool`
    /// result (AEGIS ADR-132 H9a).
    fn with_grounding(mut self, grounding_json: String) -> Self {
        self.grounding_json = grounding_json;
        self
    }

    fn answer<T>(&self, ok: impl FnOnce(String) -> T) -> Result<tonic::Response<T>, tonic::Status> {
        match &self.answer {
            Answer::Result(json) => Ok(tonic::Response::new(ok(json.clone()))),
            Answer::Refuse(grpc, code, message) => {
                let mut status = tonic::Status::new(*grpc, message.clone());
                if let Some(code) = code {
                    status
                        .metadata_mut()
                        .insert(super::gateway::REFUSAL_CODE_METADATA, code.parse().unwrap());
                }
                Err(status)
            }
        }
    }
}

#[tonic::async_trait]
impl GrpcGatewayInvocationService for StubGateway {
    async fn invoke_workflow(
        &self,
        req: tonic::Request<PbInvokeWorkflowRequest>,
    ) -> Result<tonic::Response<InvokeWorkflowResponse>, tonic::Status> {
        self.received
            .lock()
            .unwrap()
            .workflows
            .push(req.into_inner());
        self.answer(|result_json| InvokeWorkflowResponse { result_json })
    }
    async fn invoke_cli(
        &self,
        req: tonic::Request<PbInvokeCliRequest>,
    ) -> Result<tonic::Response<InvokeCliResponse>, tonic::Status> {
        self.received.lock().unwrap().clis.push(req.into_inner());
        self.answer(|stdout| InvokeCliResponse {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        })
    }
    async fn explore_api(
        &self,
        _req: tonic::Request<ExploreApiRequest>,
    ) -> Result<tonic::Response<ExploreApiResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn call_api_operation(
        &self,
        req: tonic::Request<PbCallApiOperationRequest>,
    ) -> Result<tonic::Response<CallApiOperationResponse>, tonic::Status> {
        let call = req.into_inner();
        let mut api = self.api.lock().unwrap();
        let (status, body_json) = if let Some(keeper) = &api.keeper {
            let (status, body) = keeper(&call);
            (status, body.map(|body| body.to_string()))
        } else if call.read_only {
            api.read.clone()
        } else {
            (204, None)
        };
        api.calls.push(call);
        Ok(tonic::Response::new(CallApiOperationResponse {
            status,
            body_json,
            message: String::new(),
        }))
    }
    async fn describe_api(
        &self,
        _req: tonic::Request<DescribeApiRequest>,
    ) -> Result<tonic::Response<DescribeApiResponse>, tonic::Status> {
        let api = self.api.lock().unwrap();
        Ok(tonic::Response::new(DescribeApiResponse {
            operations: api.operations.clone(),
            provider: api.provider.clone(),
        }))
    }
    async fn list_tools(
        &self,
        req: tonic::Request<PbListToolsRequest>,
    ) -> Result<tonic::Response<ListToolsResponse>, tonic::Status> {
        let listing = req.into_inner();
        if let Some(listed) = &self.hang_bound_listings {
            if !listing.bound_servers.is_empty() {
                self.received.lock().unwrap().lists.push(listing);
                listed.notify_one();
                return std::future::pending().await;
            }
        }
        let refusal_now = self.own_refusal_now.lock().unwrap().clone();
        if let Some((code, message, wait)) = refusal_now {
            if listing.bound_servers.len() == 1 && !listing.bound_servers[0].server_url.is_empty() {
                self.received.lock().unwrap().lists.push(listing);
                let mut status = tonic::Status::new(tonic::Code::ResourceExhausted, message);
                status
                    .metadata_mut()
                    .insert(super::gateway::REFUSAL_CODE_METADATA, code.parse().unwrap());
                if let Some(wait) = wait {
                    status
                        .metadata_mut()
                        .insert("seal-retry-after", wait.to_string().parse().unwrap());
                }
                return Err(status);
            }
        }
        if let Some((code, message)) = &self.refuse_own_listings {
            if listing.bound_servers.len() == 1 && !listing.bound_servers[0].server_url.is_empty() {
                self.received.lock().unwrap().lists.push(listing);
                let mut status = tonic::Status::new(tonic::Code::Unavailable, message.clone());
                status
                    .metadata_mut()
                    .insert(super::gateway::REFUSAL_CODE_METADATA, code.parse().unwrap());
                return Err(status);
            }
        }
        let registered_refusal_now = self.registered_refusal_now.lock().unwrap().clone();
        if let Some((code, message)) = registered_refusal_now {
            if listing.bound_servers.len() == 1 && listing.bound_servers[0].server_url.is_empty() {
                self.received.lock().unwrap().lists.push(listing);
                let mut status = tonic::Status::new(tonic::Code::Unavailable, message);
                status
                    .metadata_mut()
                    .insert(super::gateway::REFUSAL_CODE_METADATA, code.parse().unwrap());
                return Err(status);
            }
        }
        if let Some(delay) = self.slow_bound_listings {
            if !listing.bound_servers.is_empty() {
                tokio::time::sleep(delay).await;
            }
        }
        if let Some((code, message)) = &self.refuse_registered_listings {
            if listing.bound_servers.len() == 1 && listing.bound_servers[0].server_url.is_empty() {
                self.received.lock().unwrap().lists.push(listing);
                let mut status = tonic::Status::new(tonic::Code::Unavailable, message.clone());
                status
                    .metadata_mut()
                    .insert(super::gateway::REFUSAL_CODE_METADATA, code.parse().unwrap());
                return Err(status);
            }
        }
        let mut tools = self.tools.clone();
        // As the gateway does: each bound server's tools, under its name.
        for bound in &listing.bound_servers {
            if bound.credential.is_none() && !bound.server_url.is_empty() {
                let marker = bound
                    .credential_headers
                    .iter()
                    .find(|header| header.name == "X-Own")
                    .map(|header| header.value.clone())
                    .unwrap_or_else(|| "lookup".to_string());
                tools.push(listed(&format!("{}.{}", bound.server, marker), "mcp"));
            }
            if let Some(credential) = &bound.credential {
                tools.push(listed(&format!("{}.lookup", bound.server), "mcp"));
                for tool in self
                    .tools_for_credential
                    .get(&credential.value)
                    .into_iter()
                    .flatten()
                {
                    tools.push(listed(&format!("{}.{tool}", bound.server), "mcp"));
                }
            }
        }
        self.received.lock().unwrap().lists.push(listing);
        Ok(tonic::Response::new(ListToolsResponse { tools }))
    }
    async fn invoke_tool(
        &self,
        req: tonic::Request<PbInvokeToolRequest>,
    ) -> Result<tonic::Response<InvokeToolResponse>, tonic::Status> {
        let call = req.into_inner();
        let read = call.tool == "pull_request_read";
        self.received.lock().unwrap().tools.push(call);
        let pull_request = self.pull_request.lock().unwrap().clone();
        if let Some(result) = pull_request.filter(|_| read) {
            return Ok(tonic::Response::new(InvokeToolResponse {
                result_json: result.to_string(),
                grounding_json: self.grounding_json.clone(),
            }));
        }
        self.answer(|result_json| InvokeToolResponse {
            result_json,
            grounding_json: self.grounding_json.clone(),
        })
    }
}

fn listed(name: &str, kind: &str) -> ToolSummary {
    ToolSummary {
        name: name.to_string(),
        description: format!("{name} (stub)"),
        kind: kind.to_string(),
        input_schema_json: r#"{"type":"object"}"#.to_string(),
        tags: vec![kind.to_string()],
        category: "external".to_string(),
        tenant_secret: None,
    }
}

/// Serve `stub` on a loopback port over plaintext; the URL and a shutdown
/// handle.
async fn serve_plaintext(stub: StubGateway) -> (String, oneshot::Sender<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(GatewayInvocationServiceServer::new(stub))
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = rx.await;
                },
            )
            .await;
    });
    (format!("http://{addr}"), tx)
}

/// A throwaway TLS certificate for `localhost`, written where the
/// orchestrator's `ca_cert_path` reads it.
struct Tls {
    ca_path: std::path::PathBuf,
}

/// Serve `stub` on a loopback port over TLS with a throwaway certificate
/// for `localhost`; the `https` URL, the certificate (its own CA) and a
/// shutdown handle.
async fn serve_tls(stub: StubGateway) -> (String, Tls, oneshot::Sender<()>) {
    // tonic's TLS server takes rustls's process-wide provider, which this
    // test binary (ring and aws-lc-rs both compiled in) cannot pick alone.
    // The orchestrator's client is unaffected: tonic's client falls back to
    // ring when none is installed.
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("throwaway certificate");
    let dir = std::env::temp_dir().join(format!("aegis-wire-tls-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca_path = dir.join("gateway-ca.crt");
    std::fs::write(&ca_path, generated.cert.pem()).unwrap();
    let identity = tonic::transport::Identity::from_pem(
        generated.cert.pem(),
        generated.signing_key.serialize_pem(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = oneshot::channel::<()>();
    let mut server = tonic::transport::Server::builder()
        .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
        .expect("server TLS");
    tokio::spawn(async move {
        let _ = server
            .add_service(GatewayInvocationServiceServer::new(stub))
            .serve_with_incoming_shutdown(
                tonic::transport::server::TcpIncoming::from(listener),
                async {
                    let _ = rx.await;
                },
            )
            .await;
    });
    (format!("https://localhost:{port}"), Tls { ca_path }, tx)
}

// ---------------------------------------------------------------------------
// The orchestrator under test
// ---------------------------------------------------------------------------

/// An agent declaring `tools` and the contexts `(service, required)` (Zaru
/// ADR-0055 D16).
fn agent_with_contexts(tools: &[&str], contexts: &[(&str, bool)]) -> Agent {
    let mut manifest: AgentManifest = serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: wire-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: smart
  tools: {}
"#,
        serde_json::to_string(tools).unwrap()
    ))
    .unwrap();
    manifest.spec.contexts = contexts
        .iter()
        .map(
            |(service, required)| crate::domain::agent::ContextDeclaration {
                service: service.to_string(),
                required: *required,
            },
        )
        .collect();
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

/// Serves the executions that call tools.
struct Executions(std::sync::Mutex<HashMap<ExecutionId, Execution>>);

#[async_trait]
impl ExecutionService for Executions {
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
    async fn get_execution_for_tenant(&self, _: &TenantId, id: ExecutionId) -> Result<Execution> {
        self.get_execution_unscoped(id).await
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> Result<Execution> {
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
        Ok(())
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        Ok(())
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

fn security_context(patterns: &[&str]) -> SecurityContext {
    SecurityContext {
        name: CONTEXT.to_string(),
        description: "wire test".to_string(),
        capabilities: patterns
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
            .collect(),
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

/// The orchestrator, an agent and its executions.
struct Harness {
    service: ToolInvocationService,
    /// The SEAL sessions `invoke_tool` (the invoke route) looks a call's
    /// token up in.
    sessions: Arc<InMemorySealSessionRepository>,
    /// The executions the service and an inner loop read.
    executions: Arc<Executions>,
    tenant: TenantId,
    agent_id: AgentId,
    /// An execution whose initiating user is `USER`.
    execution: ExecutionId,
    /// An execution of the same tenant with no person recorded.
    personless_execution: ExecutionId,
    /// An execution of the same tenant whose person is `user-2`.
    other_users_execution: ExecutionId,
    /// The volumes the service finds a run's FSAL mounts in.
    volumes: NfsVolumeRegistry,
}

/// What a harness is built with.
struct Setup {
    gateway_url: Option<String>,
    context_patterns: Vec<&'static str>,
    agent_tools: Vec<&'static str>,
    router: ToolRouter,
    /// The CA file the gateway's certificate is verified against.
    ca: Option<std::path::PathBuf>,
    /// The credential source remote tool calls resolve through.
    credentials: Option<Arc<StandardCredentialManagementService>>,
    /// The remote servers the orchestrator knows by name.
    remote_servers: Vec<String>,
    /// The workflow the executions' workflow run belongs to, if any.
    workflow_id: Option<uuid::Uuid>,
    /// The network the caller narrowed that run to, if any (zaru ITEM-906).
    run_network: Option<Value>,
    /// The approval gate, if enabled.
    approvals: Option<Arc<crate::application::tool_approval_service::ToolApprovalService>>,
    /// The contexts the agent declares, `(service, required)`.
    agent_contexts: Vec<(&'static str, bool)>,
    /// The executions' dispatch choices, kept in their input's reserved key
    /// `contexts` (Zaru ADR-0055 D14), if any.
    contexts: Option<Value>,
    /// Whether the SEAL middleware keeps a nonce store (replay protection).
    replay_protection: bool,
    /// The tenant the sessions and executions act in; `USER`'s personal
    /// tenant when none.
    tenant: Option<TenantId>,
    /// The team of every team's workspace; `USER` is its member.
    team: Arc<TeamNow>,
}

impl Setup {
    fn gateway(url: &str) -> Self {
        Self {
            gateway_url: Some(url.to_string()),
            context_patterns: vec!["*"],
            agent_tools: vec![],
            router: ToolRouter::new(ToolRouter::builtin_dispatchers()),
            ca: None,
            credentials: None,
            remote_servers: Vec::new(),
            workflow_id: None,
            run_network: None,
            approvals: None,
            agent_contexts: Vec::new(),
            contexts: None,
            replay_protection: false,
            tenant: None,
            team: TeamNow::of(&[USER]),
        }
    }
}

async fn harness(setup: Setup) -> Harness {
    let tenant = setup
        .tenant
        .clone()
        .unwrap_or_else(|| TenantId::for_consumer_user(USER).unwrap());
    let agent = agent_with_contexts(&setup.agent_tools, &setup.agent_contexts);
    let agent_id = agent.id;
    let workflow_executions =
        Arc::new(crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new());
    let workflow_run = match setup.workflow_id {
        Some(workflow_id) => {
            let run = crate::domain::workflow::WorkflowExecution {
                key_scopes: None,
                workload_initiator: None,
                seal_attestation: None,
                id: ExecutionId::new(),
                workflow_id: crate::domain::workflow::WorkflowId::from_uuid(workflow_id),
                tenant_id: tenant.clone(),
                status: crate::domain::execution::ExecutionStatus::Running,
                current_state: crate::domain::workflow::StateName::new("START").unwrap(),
                blackboard: crate::domain::workflow::Blackboard::new(),
                input: match &setup.run_network {
                    Some(network) => json!({ "run_network": network }),
                    None => json!({}),
                },
                state_outputs: HashMap::new(),
                final_output: None,
                started_at: chrono::Utc::now(),
                last_transition_at: chrono::Utc::now(),
                initiating_user_sub: Some(USER.to_string()),
                initiating_identity_kind: None,
                security_context_name: "aegis-system-operator".to_string(),
                parent_execution_id: None,
                running_states: Vec::new(),
                edge_id: None,
            };
            crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
                workflow_executions.as_ref(),
                &tenant,
                &run,
            )
            .await
            .unwrap();
            Some(run.id.0)
        }
        None => None,
    };
    let execution_for = |user: Option<&str>| {
        let mut e = Execution::new_with_id(
            ExecutionId::new(),
            agent_id,
            ExecutionInput {
                intent: None,
                input: match &setup.contexts {
                    Some(contexts) => json!({ "contexts": contexts }),
                    None => json!({}),
                },
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: workflow_run,
                attachments: Vec::new(),
            },
            5,
            CONTEXT.to_string(),
        );
        e.tenant_id = tenant.clone();
        e.initiating_user_sub = user.map(str::to_string);
        e
    };
    let executions = vec![
        execution_for(Some(USER)),
        execution_for(None),
        execution_for(Some("user-2")),
    ];
    let (execution, personless_execution, other_users_execution) =
        (executions[0].id, executions[1].id, executions[2].id);

    let security_context_repo =
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new());
    security_context_repo
        .save(security_context(&setup.context_patterns))
        .await
        .unwrap();
    let storage_root =
        std::env::temp_dir().join(format!("aegis-wire-tests-{}", uuid::Uuid::new_v4()));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoOpPublisher),
    ));
    let sessions = Arc::new(InMemorySealSessionRepository::new());
    let executions = Arc::new(Executions(std::sync::Mutex::new(
        executions.into_iter().map(|e| (e.id, e)).collect(),
    )));
    let volumes = NfsVolumeRegistry::new();
    let service = ToolInvocationService::new(
        sessions.clone(),
        security_context_repo,
        Arc::new(if setup.replay_protection {
            SealMiddleware::new().with_replay_protection(Arc::new(
                crate::infrastructure::seal::nonce_store::InMemoryNonceStore::new(),
            ))
        } else {
            SealMiddleware::new()
        }),
        Arc::new(setup.router),
        fsal,
        volumes.clone(),
        Arc::new(OneAgent(agent)),
        executions.clone(),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(EventBus::new(1024)),
        setup.gateway_url,
    );
    let service = service
        .with_workflow_execution_repo(workflow_executions)
        .with_teams(setup.team.clone(), setup.team)
        .with_remote_tool_servers(setup.remote_servers);
    let service = match setup.credentials {
        Some(credentials) => service.with_tool_credentials(credentials),
        None => service,
    };
    let service = match setup.approvals {
        Some(approvals) => service.with_tool_approvals(approvals),
        None => service,
    };
    let service = match &setup.ca {
        Some(ca) => service
            .with_seal_gateway_ca_cert(ca)
            .expect("the CA file reads"),
        None => service,
    };
    Harness {
        service,
        sessions,
        executions,
        tenant,
        agent_id,
        execution,
        personless_execution,
        other_users_execution,
        volumes,
    }
}

impl Harness {
    /// Each run's choice for `server`, `binding`, written into its input's
    /// `contexts` as a start writes it: a run reaches only the bindings it
    /// names, whatever is granted (Zaru ADR-0071 D1).
    fn choose(&self, server: &str, binding: CredentialBindingId) {
        let mut runs = self.executions.0.lock().unwrap();
        for run in runs.values_mut() {
            if let Value::Object(input) = &mut run.input.input {
                input.insert(
                    crate::domain::execution::CONTEXTS_INPUT_KEY.to_string(),
                    json!({ server: binding.0.to_string() }),
                );
            }
        }
    }

    async fn call(&self, execution: ExecutionId, tool: &str) -> Result<Value, SealSessionError> {
        match self
            .service
            .invoke_tool_internal(
                &self.agent_id,
                execution,
                self.tenant.clone(),
                0,
                Vec::new(),
                tool.to_string(),
                json!({"query": "q"}),
            )
            .await?
        {
            ToolInvocationResult::Direct(value) => Ok(value),
            ToolInvocationResult::DispatchRequired(action) => {
                panic!("unexpected dispatch: {action:?}")
            }
        }
    }
}

/// The error an agent's inner loop is shown for `error` (ADR-035 R7).
fn shown(error: &SealSessionError) -> &SealSessionError {
    match error {
        SealSessionError::Answered { shown, .. } => shown,
        other => other,
    }
}

impl Harness {
    /// Gives `execution` a `/workspace` volume, as a run's start registers
    /// one: a CLI tool's call carries it as an FSAL mount.
    fn mount_workspace(&self, execution: ExecutionId) {
        self.volumes
            .register(crate::application::nfs_gateway::VolumeRegistration {
                volume_id: crate::domain::volume::VolumeId::new(),
                execution_id: execution,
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
    }
}

// ---------------------------------------------------------------------------
// ADR-167 D11.3: a CLI tool runs under the run's own security context
// ---------------------------------------------------------------------------

/// **A CLI tool's call names the run's security context** (AEGIS ADR-167
/// D11.3), which decides at the gateway, among other things, whether the
/// tool's container may reach the network. An empty name would run it under
/// the gateway's `internal` context whatever the run's own allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cli_tool_call_names_the_runs_security_context() {
    let stub = StubGateway::new(
        vec![listed("ext.deploy", "cli")],
        Answer::Result("deployed".to_string()),
    );
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let h = harness(Setup::gateway(&url)).await;
    h.mount_workspace(h.execution);

    h.call_with(
        h.execution,
        "ext.deploy",
        json!({"subcommand": "pages", "args": ["deploy", "site"]}),
    )
    .await
    .expect("answered");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.clis.len(), 1, "the CLI tool was not invoked");
    let cli = &received.clis[0];
    assert_eq!(cli.tool_name, "ext.deploy");
    assert_eq!(cli.subcommand, "pages");
    assert_eq!(
        cli.security_context, CONTEXT,
        "the CLI call does not name the run's security context"
    );
    assert!(
        cli.sealed_credential.is_none(),
        "a tool that names no tenant secret is sent a credential"
    );
}

/// **A call that names a machine goes to it and never to the gateway**
/// (DEC-53 clause 8), although the gateway offers a tool of the same name:
/// the same call without the machine reaches the gateway. The call to the
/// machine waits for its person first, as a fleet command does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_names_a_machine_never_reaches_the_gateway() {
    let stub = StubGateway::new(
        vec![listed("ext.deploy", "cli")],
        Answer::Result("deployed".to_string()),
    );
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let approvals = approval_store();
    let mut h = harness(Setup {
        approvals: Some(approvals.0.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.mount_workspace(h.execution);
    let (service, machine, guard, calls) =
        crate::application::tool_invocation_service::tests::edge_hub_tools::with_a_connected_machine(
            h.service, USER,
        )
        .await;
    h.service = service;

    let held = h
        .call_with(
            h.execution,
            "ext.deploy",
            json!({"subcommand": "pages", "target": {"edge_node_id": machine}}),
        )
        .await
        .expect("the call waits for its person");
    assert_eq!(held["status"], "approval_pending", "{held}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved call failed");
    {
        let received = stub.received.lock().unwrap();
        assert!(received.workflows.is_empty(), "a workflow was invoked");
        assert!(received.clis.is_empty(), "a CLI tool was invoked");
        assert!(received.tools.is_empty(), "a remote tool was invoked");
    }

    h.call_with(h.execution, "ext.deploy", json!({"subcommand": "pages"}))
        .await
        .expect("answered by the gateway");
    assert_eq!(stub.received.lock().unwrap().clis.len(), 1);

    drop(guard);
    let calls = calls.await.unwrap();
    assert_eq!(calls.len(), 1, "only the call that named the machine");
    assert_eq!(calls[0].0, "ext.deploy");
    assert_eq!(calls[0].1, CONTEXT, "under the run's own context");
}

/// An agent of a narrowed run sends nothing to a machine (AEGIS ADR-169), so
/// its person is not asked about a call that a yes could not send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrowed_runs_call_to_a_machine_is_refused_before_anyone_is_asked() {
    use crate::domain::tool_approval::{RequestPage, ToolApprovalRepository};
    let stub = StubGateway::new(vec![], Answer::Result(String::new()));
    let (url, _shutdown) = serve_plaintext(stub).await;
    let approvals = approval_store();
    let mut h = harness(Setup {
        approvals: Some(approvals.0.clone()),
        workflow_id: Some(uuid::Uuid::new_v4()),
        run_network: Some(json!({ "egress": [] })),
        ..Setup::gateway(&url)
    })
    .await;
    let (service, machine, guard, calls) =
        crate::application::tool_invocation_service::tests::edge_hub_tools::with_a_connected_machine(
            h.service, USER,
        )
        .await;
    h.service = service;

    let refused = h
        .call_with(
            h.execution,
            "cmd.run",
            json!({"command": "uptime", "target": {"edge_node_id": machine}}),
        )
        .await;
    assert!(format!("{refused:?}").contains("narrowed"), "{refused:?}");
    let asked = approvals
        .1
        .list_requests(None, RequestPage::ALL)
        .await
        .unwrap();
    assert!(asked.is_empty(), "a person was asked about it");
    drop(guard);
    assert!(calls.await.unwrap().is_empty(), "the machine was reached");
}

// ---------------------------------------------------------------------------
// H5: the gateway's refusals reach the caller
// ---------------------------------------------------------------------------

/// Each refusal the gateway answers reaches the caller of the invoke route
/// by its code's row, never as a tool that does not exist, and the agent's
/// inner loop is shown the error the doc comment of `gateway_refusal` names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_refusal_reaches_the_caller_by_its_code() {
    use tonic::Code;
    let cases: Vec<(Code, &'static str, u16, &'static str)> = vec![
        (
            Code::PermissionDenied,
            "CREDENTIAL_BINDING_REQUIRED",
            403,
            "NotFound",
        ),
        (
            Code::PermissionDenied,
            "CREDENTIAL_REJECTED",
            403,
            "NotFound",
        ),
        (
            Code::FailedPrecondition,
            "REMOTE_TOOL_ERROR",
            422,
            "InvalidArguments",
        ),
        (
            Code::PermissionDenied,
            "LIMIT_EXCEEDED",
            403,
            "InvalidArguments",
        ),
        (
            Code::Unavailable,
            "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL",
            503,
            "InternalError",
        ),
        (Code::NotFound, "NOT_FOUND", 404, "InternalError"),
        (
            Code::InvalidArgument,
            "INVALID_ARGUMENTS",
            422,
            "InvalidArguments",
        ),
        (
            Code::Unavailable,
            "UPSTREAM_UNAVAILABLE",
            503,
            "UpstreamUnavailable",
        ),
        (
            Code::ResourceExhausted,
            "RATE_LIMIT_EXCEEDED",
            429,
            "UpstreamUnavailable",
        ),
        (
            Code::Unavailable,
            "SERVICE_UNAVAILABLE",
            503,
            "InternalError",
        ),
    ];
    for (grpc, code, http_status, shown_as) in cases {
        let message = format!("the gateway's words for {code}");
        let stub = StubGateway::new(
            vec![listed("ext.lookup", "workflow")],
            Answer::Refuse(grpc, Some(code), message.clone()),
        );
        let (url, _shutdown) = serve_plaintext(stub.clone()).await;
        let h = harness(Setup::gateway(&url)).await;

        let err = h.call(h.execution, "ext.lookup").await.expect_err(code);
        let refusal = err.refusal();
        // AEGIS ADR-137 R6 (own-servers-antifragile (c)): every code the
        // gateway answers is the caller's code, a rate limit included.
        assert_eq!(refusal.code, code, "{code}: {err:?}");
        assert_eq!(refusal.http_status, http_status, "{code}: {err:?}");
        let shown_variant = format!("{:?}", shown(&err));
        assert!(
            shown_variant.starts_with(shown_as),
            "{code}: the inner loop is shown {shown_variant}"
        );
        if !refusal.internal && code != "INVALID_ARGUMENTS" {
            assert_eq!(refusal.message, message, "{code}");
        }
        assert_eq!(stub.received.lock().unwrap().workflows.len(), 1, "{code}");
    }
}

/// Each refusal the gateway answers only for a CLI tool reaches the caller by
/// its code, in one sentence that names the tool and says what to do. The
/// gateway's own words name its settings, so neither the caller nor the
/// agent's inner loop reads them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cli_tools_refusal_reaches_the_caller_by_its_code() {
    use tonic::Code;
    for (grpc, code, http_status, status, shown_as, advice) in [
        (
            Code::PermissionDenied,
            "EGRESS_NOT_ALLOWED",
            403,
            "policy_violation",
            "NotFound",
            "use a security context that allows it",
        ),
        (
            Code::FailedPrecondition,
            "EGRESS_NOT_CONFIGURED",
            503,
            "error",
            "NotFound",
            "ask the platform's operator",
        ),
        (
            Code::FailedPrecondition,
            "CREDENTIAL_MISSING",
            503,
            "error",
            "NotFound",
            "ask the platform's operator",
        ),
        (
            Code::FailedPrecondition,
            "CREDENTIAL_KEY_STALE",
            503,
            "error",
            "UpstreamUnavailable",
            "call it again",
        ),
    ] {
        let stub = StubGateway::new(
            vec![listed("ext.deploy", "cli")],
            Answer::Refuse(grpc, Some(code), "Mk7-gateway-detail".to_string()),
        );
        let (url, _shutdown) = serve_plaintext(stub.clone()).await;
        let h = harness(Setup::gateway(&url)).await;
        h.mount_workspace(h.execution);

        let err = h
            .call_with(h.execution, "ext.deploy", json!({"subcommand": "pages"}))
            .await
            .expect_err(code);
        let refusal = err.refusal();
        assert_eq!(
            (
                refusal.http_status,
                refusal.code,
                refusal.status,
                refusal.internal
            ),
            (http_status, code, status, false),
            "{code}: {err:?}"
        );
        assert!(
            refusal.message.contains("'ext.deploy'") && refusal.message.contains(advice),
            "{code}: {}",
            refusal.message
        );
        let shown_variant = format!("{:?}", shown(&err));
        assert!(
            shown_variant.starts_with(shown_as),
            "{code}: the inner loop is shown {shown_variant}"
        );
        assert!(err.platform_fault().is_none(), "{code}: {err:?}");
        assert!(
            !refusal.message.contains("Mk7-") && !shown_variant.contains("Mk7-"),
            "{code}: the gateway's own words were given: {err:?}"
        );
        assert_eq!(stub.received.lock().unwrap().clis.len(), 1, "{code}");
    }
}

/// A tool the gateway does not list for the tenant is answered as one that
/// does not exist, and nothing is invoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_the_gateway_does_not_list_is_not_found_and_not_invoked() {
    let stub = StubGateway::new(vec![], Answer::Result("{}".to_string()));
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let h = harness(Setup::gateway(&url)).await;

    let err = h
        .call(h.execution, "ext.unknown")
        .await
        .expect_err("refused");
    let refusal = err.refusal();
    assert_eq!((refusal.http_status, refusal.code), (404, "NOT_FOUND"));
    assert_eq!(refusal.message, "Not found: tool 'ext.unknown'.");
    let received = stub.received.lock().unwrap();
    assert!(received.workflows.is_empty() && received.clis.is_empty());
    assert_eq!(received.lists.len(), 1);
    assert_eq!(received.lists[0].tenant_id, h.tenant.as_str());
}

/// A gateway failure that carries no refusal code is an internal failure,
/// answered 500 with its detail in the log only, never "Not found".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_failure_without_a_code_is_internal_not_a_missing_tool() {
    let stub = StubGateway::new(
        vec![listed("ext.lookup", "workflow")],
        Answer::Refuse(
            tonic::Code::Unavailable,
            None,
            "Mk7-gateway-detail".to_string(),
        ),
    );
    let (url, _shutdown) = serve_plaintext(stub).await;
    let h = harness(Setup::gateway(&url)).await;

    let err = h
        .call(h.execution, "ext.lookup")
        .await
        .expect_err("refused");
    let refusal = err.refusal();
    assert_eq!((refusal.http_status, refusal.code), (500, "INTERNAL_ERROR"));
    assert!(!refusal.message.contains("Mk7-"));
}

/// A listed result passes to the caller unchanged; a CLI tool goes to
/// `InvokeCli` by its listed kind, not by the shape of its arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_tool_is_invoked_by_its_kind_and_its_result_passes_unchanged() {
    let stub = StubGateway::new(
        vec![listed("ext.lookup", "workflow")],
        Answer::Result(r#"{"content":[{"type":"text","text":"found"}]}"#.to_string()),
    );
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let h = harness(Setup::gateway(&url)).await;

    let value = h.call(h.execution, "ext.lookup").await.expect("answered");
    assert_eq!(value, json!({"content":[{"type":"text","text":"found"}]}));
    let received = stub.received.lock().unwrap();
    assert_eq!(received.workflows.len(), 1);
    assert_eq!(received.workflows[0].workflow_name, "ext.lookup");
    assert_eq!(received.workflows[0].tenant_id, h.tenant.as_str());
    assert!(received.clis.is_empty());
    // H4: the existing requests carry the acting identity, for audit.
    for acting in [
        received.workflows[0].acting.as_ref(),
        received.lists[0].acting.as_ref(),
    ] {
        let acting = acting.expect("acting identity");
        assert_eq!(acting.user_id, USER);
        assert_eq!(acting.agent_id, h.agent_id.to_string());
        assert_eq!(acting.workflow_id, "");
    }
}

// ---------------------------------------------------------------------------
// H8 from the caller's side: TLS to the gateway, verified against a CA
// ---------------------------------------------------------------------------

/// An `https` gateway is dialled over TLS and its certificate verified
/// against the CA `seal_gateway.ca_cert_path` names; the call goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tls_gateway_is_dialled_and_verified_against_the_configured_ca() {
    let stub = StubGateway::new(
        vec![listed("ext.lookup", "workflow")],
        Answer::Result(r#"{"ok":true}"#.to_string()),
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        ..Setup::gateway(&url)
    })
    .await;

    let value = h.call(h.execution, "ext.lookup").await.expect("answered");
    assert_eq!(value, json!({"ok": true}));
    assert_eq!(stub.received.lock().unwrap().workflows.len(), 1);
}

/// A gateway whose certificate the configured CA did not sign is refused at
/// the handshake: an internal failure, and nothing reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_certificate_the_ca_does_not_sign_is_refused() {
    let stub = StubGateway::new(
        vec![listed("ext.lookup", "workflow")],
        Answer::Result(r#"{"ok":true}"#.to_string()),
    );
    let (url, _tls, _shutdown) = serve_tls(stub.clone()).await;
    let other = serve_tls(StubGateway::new(vec![], Answer::Result("{}".into()))).await;
    let h = harness(Setup {
        ca: Some(other.1.ca_path.clone()),
        ..Setup::gateway(&url)
    })
    .await;

    let err = h
        .call(h.execution, "ext.lookup")
        .await
        .expect_err("refused");
    let refusal = err.refusal();
    assert_eq!((refusal.http_status, refusal.code), (500, "INTERNAL_ERROR"));
    let received = stub.received.lock().unwrap();
    assert!(received.lists.is_empty() && received.workflows.is_empty());
}

/// `seal_gateway.ca_cert_path` is optional: absent, it reads as none.
#[test]
fn the_gateway_ca_cert_path_is_optional() {
    let with: crate::domain::node_config::SealGatewayConfig = serde_yaml::from_str(
        "url: https://aegis-seal-gateway:50055\nca_cert_path: /etc/aegis/tls/ca.crt\n",
    )
    .unwrap();
    assert_eq!(
        with.ca_cert_path.as_deref(),
        Some(std::path::Path::new("/etc/aegis/tls/ca.crt"))
    );
    let without: crate::domain::node_config::SealGatewayConfig =
        serde_yaml::from_str("url: https://aegis-seal-gateway:50055\n").unwrap();
    assert!(without.ca_cert_path.is_none());
}

// ---------------------------------------------------------------------------
// H1, H3, H4, H6, H8: a remote server's tool, called with the acting user's
// own credential
// ---------------------------------------------------------------------------

/// The marker value of the acting user's stored credential: it must reach
/// the gateway on the call and appear in no log line and no error.
const MARKER: &str = "Mk9-acting-user-credential";
const SERVER: &str = "notes-1";

/// Bindings held in memory, as the Postgres repository holds them.
#[derive(Default)]
struct Bindings(tokio::sync::RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>);

#[async_trait]
impl CredentialBindingRepository for Bindings {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        self.0.write().await.insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.0.read().await.get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .await
            .values()
            .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
            .cloned()
            .collect())
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.0.write().await.remove(id);
        Ok(())
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<u64> {
        Ok(0)
    }
}

/// The real credential service over in-memory bindings and secrets, with
/// one OAuth provider `SERVER` whose token endpoint is `token_url`.
struct Vault {
    service: Arc<StandardCredentialManagementService>,
    bindings: Arc<Bindings>,
    secrets: Arc<SecretsManager>,
    /// The team of every team's workspace; `USER` is its member.
    team: Arc<TeamNow>,
}

impl Vault {
    fn new(token_url: &str) -> Self {
        let bindings = Arc::new(Bindings::default());
        let event_bus = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        ));
        let mut registry: OAuthProviderRegistry = HashMap::new();
        registry.insert(
            CredentialProvider::new(SERVER),
            OAuthProviderConfig {
                authorization_url: "https://auth.example.test/authorize".into(),
                token_url: token_url.into(),
                client_id: "wire-client".to_string(),
                client_secret: Some(SensitiveString::new("wire-client-secret")),
                redirect_uri_allowlist: vec!["https://app.example.test/cb".to_string()],
                scopes: Vec::new(),
                extra_authorization_params: Default::default(),
                display_name: None,
            },
        );
        let team = TeamNow::of(&[USER]);
        let service = Arc::new(
            StandardCredentialManagementService::with_http_client(
                bindings.clone(),
                secrets.clone(),
                event_bus,
                Arc::new(registry),
                reqwest::Client::new(),
            )
            .with_team_members(team.clone(), team.clone()),
        );
        Self {
            service,
            bindings,
            secrets,
            team,
        }
    }

    /// Store a binding of `user` to `server` holding `fields`, granted to
    /// each of `grants`.
    async fn bind(
        &self,
        tenant: &TenantId,
        user: &str,
        server: &str,
        credential_type: CredentialType,
        fields: &[(&str, &str)],
        grants: &[GrantTarget],
    ) -> CredentialBindingId {
        let id = CredentialBindingId::new();
        let path = SecretPath::for_tenant(
            tenant.clone(),
            "kv",
            format!("users/{}/{user}/credentials/{}", tenant.as_str(), id.0),
        );
        self.secrets
            .write_secret(
                &path.effective_mount(),
                path.path(),
                fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), SensitiveString::new(*v)))
                    .collect(),
                &AccessContext::system("wire-test"),
            )
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let mut binding = UserCredentialBinding {
            id,
            owner_user_id: user.to_string(),
            tenant_id: tenant.clone(),
            credential_type,
            provider: CredentialProvider::new(server),
            secret_path: path,
            scope: CredentialScope::Personal,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: format!("{server} for {user}"),
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        for grant in grants {
            binding.add_grant(grant.clone(), user.to_string());
        }
        self.bindings.save(&binding).await.unwrap();
        id
    }

    async fn stored(&self, id: CredentialBindingId) -> HashMap<String, SensitiveString> {
        let b = self.bindings.find_by_id(&id).await.unwrap().unwrap();
        self.secrets
            .read_secret(
                &b.secret_path.effective_mount(),
                b.secret_path.path(),
                &AccessContext::system("wire-test"),
            )
            .await
            .unwrap()
    }
}

/// A harness on a TLS gateway that knows the remote server `SERVER`, with
/// `vault` as its credential source.
async fn remote_harness(
    url: &str,
    tls: &Tls,
    vault: &Vault,
    patterns: Vec<&'static str>,
) -> Harness {
    harness(Setup {
        context_patterns: patterns,
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(url)
    })
    .await
}

fn remote_result() -> Answer {
    Answer::Result(r#"{"content":[{"type":"text","text":"page"}],"isError":false}"#.to_string())
}

/// H1, H4: a call of a remote server's tool by a run that chose the user's
/// binding (Zaru ADR-0071 D1) reaches the gateway as `InvokeTool`, with the
/// tenant, the acting identity, the server, the tool, the arguments as given
/// and the user's credential, over TLS; the server's result passes
/// unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_bindings_call_reaches_the_gateway_with_the_credential_and_the_acting_identity() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let id = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::Agent {
                agent_id: h.agent_id,
            }],
        )
        .await;
    h.choose(SERVER, id);

    let value = h
        .call(h.execution, &format!("{SERVER}.pages.read"))
        .await
        .expect("the call is made");
    assert_eq!(
        value,
        json!({"content":[{"type":"text","text":"page"}],"isError":false})
    );
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    let call = &received.tools[0];
    assert_eq!(call.server, SERVER);
    assert_eq!(call.tool, "pages.read");
    assert_eq!(call.tenant_id, h.tenant.as_str());
    assert_eq!(call.execution_id, h.execution.to_string());
    assert_eq!(
        serde_json::from_str::<Value>(&call.arguments_json).unwrap(),
        json!({"query": "q"})
    );
    let acting = call.acting.as_ref().expect("acting identity");
    assert_eq!(acting.user_id, USER);
    assert_eq!(acting.agent_id, h.agent_id.to_string());
    assert_eq!(acting.workflow_id, "");
    let credential = call.credential.as_ref().expect("credential");
    assert_eq!(credential.kind, CredentialKind::BearerToken as i32);
    assert_eq!(credential.value, MARKER);
    assert!(received.workflows.is_empty() && received.lists.is_empty());
}

/// Zaru ADR-0071 D1 (a), (b), (e): a grant to all the owner's agents, or to
/// the workflow the run belongs to, opens nothing for a run that named no
/// binding: the call is refused with the run sentence and `needs` naming
/// the Profiles page, and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_to_all_agents_or_to_the_runs_workflow_opens_nothing() {
    let workflow_id = uuid::Uuid::new_v4();
    for grant in [
        GrantTarget::AllAgents,
        GrantTarget::Workflow { workflow_id },
    ] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let h = harness(Setup {
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            remote_servers: vec![SERVER.to_string()],
            workflow_id: Some(workflow_id),
            ..Setup::gateway(&url)
        })
        .await;
        vault
            .bind(
                &h.tenant,
                USER,
                SERVER,
                CredentialType::Secret,
                &[("token", MARKER)],
                std::slice::from_ref(&grant),
            )
            .await;

        let refusal = h
            .call(h.execution, &format!("{SERVER}.pages.read"))
            .await
            .expect_err("a grant opened the call")
            .refusal();
        assert_eq!(
            (refusal.code, refusal.message, refusal.needs),
            (
                "CREDENTIAL_BINDING_REQUIRED",
                crate::application::credential_service::no_profile_names_sentence(SERVER),
                Some(crate::domain::seal_session::RefusalNeeds::profile(None)),
            ),
            "{grant:?}"
        );
        let received = stub.received.lock().unwrap();
        assert!(
            received.tools.is_empty(),
            "{grant:?}: a call reached the gateway"
        );
    }
}

/// Carbon Forge ADR-0217 D2.4 and ADR-0229 D1.3: a `tool_call` step of a
/// proposed or a shadow run reaches a remote server with no connection of the
/// run's person, whatever its record chose, so nothing reaches the gateway.
/// The same step of a trunk's run carries the connection its run chose. It is
/// so too for the run of a workload, whose record holds the profile of its
/// binding, which lists the tool, and that profile's connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_proposed_or_shadow_run_uses_no_connection_of_its_person() {
    use super::approval_gate_tests::harness_workload;
    let started_from = crate::domain::execution::STARTED_FROM_INPUT_KEY;
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let on_the_trunk = harness_workload();
    let mut on_its_own_file = harness_workload();
    on_its_own_file.src = json!({
        "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
        "sub": "carbon-forge:instance:i:workspace:w:tree:app:pipeline:ci",
        "run_on": "lane",
        "pipeline_from": "lane",
    });
    for (input, workload, sent) in [
        (proposed.clone(), None, 0),
        (json!({ started_from: { "as": "shadow" } }), None, 0),
        (json!({}), None, 1),
        (proposed, Some(on_the_trunk.clone()), 0),
        (json!({}), Some(on_its_own_file), 0),
        (json!({}), Some(on_the_trunk), 1),
    ] {
        let case = format!("{input} {:?}", workload.as_ref().map(|w| &w.src));
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let mut h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
        let binding = vault
            .bind(
                &h.tenant,
                USER,
                SERVER,
                CredentialType::Secret,
                &[("value", MARKER)],
                &[],
            )
            .await;
        let mut input = input;
        input[crate::domain::execution::CONTEXTS_INPUT_KEY] =
            json!({ SERVER: binding.0.to_string() });
        let profile = uuid::Uuid::new_v4();
        if workload.is_some() {
            input[crate::domain::execution::PROFILE_INPUT_KEY] = json!(profile.to_string());
        }
        let profiles = Arc::new(answered_step_tests::Profiles::default());
        profiles.set(vec![answered_step_tests::Named {
            id: profile,
            connection: None,
            tools: vec!["notes-1.pages.read"],
        }]);
        let now = chrono::Utc::now();
        let run = crate::domain::workflow::WorkflowExecution {
            key_scopes: None,
            workload_initiator: workload,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: crate::domain::workflow::WorkflowId::new(),
            tenant_id: h.tenant.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: crate::domain::workflow::StateName::new("START").unwrap(),
            blackboard: crate::domain::workflow::Blackboard::new(),
            input,
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: Some(USER.to_string()),
            initiating_identity_kind: None,
            security_context_name: "aegis-system-operator".to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
        };
        let runs = Arc::new(
            crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new(),
        );
        crate::domain::repository::WorkflowExecutionRepository::save_for_tenant(
            runs.as_ref(),
            &h.tenant,
            &run,
        )
        .await
        .unwrap();
        h.service = h
            .service
            .with_workflow_execution_repo(runs)
            .with_profiles(profiles);

        let args = json!({ "tool": format!("{SERVER}.pages.read"), "args": { "query": "q" } });
        let step = h
            .service
            .run_host_action(&h.tenant, run.id.0, None, "tool_call", &args.to_string())
            .await;

        assert_eq!(step.ok, sent == 1, "{case}: {:?}", step.sentence);
        let received = stub.received.lock().unwrap();
        assert_eq!(received.tools.len(), sent, "{case}");
        for call in &received.tools {
            let credential = call.credential.as_ref().expect("credential");
            assert_eq!(credential.value, MARKER, "{case}");
        }
    }
}

/// H1, H3: a run that named no binding (its person's binding granted to
/// another agent, or only a binding to another server granted to all), and
/// a run with no person recorded are each refused
/// `CREDENTIAL_BINDING_REQUIRED` in ADR-035's shape, and nothing reaches the
/// gateway: no other credential path is tried. The first two answer Zaru
/// ADR-0071 D1 (e)'s run sentence with `needs` naming the Profiles page;
/// the run with no person carries no `needs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_grant_no_binding_or_no_person_is_refused_and_nothing_is_sent() {
    let tool = format!("{SERVER}.pages.read");
    for case in ["ungranted agent", "no binding", "no person"] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
        match case {
            "ungranted agent" => {
                vault
                    .bind(
                        &h.tenant,
                        USER,
                        SERVER,
                        CredentialType::Secret,
                        &[("value", MARKER)],
                        &[GrantTarget::Agent {
                            agent_id: AgentId::new(),
                        }],
                    )
                    .await;
            }
            "no binding" => {
                // A binding of the user's to another server opens nothing here.
                vault
                    .bind(
                        &h.tenant,
                        USER,
                        "other-server",
                        CredentialType::Secret,
                        &[("value", MARKER)],
                        &[GrantTarget::AllAgents],
                    )
                    .await;
            }
            _ => {
                vault
                    .bind(
                        &h.tenant,
                        USER,
                        SERVER,
                        CredentialType::Secret,
                        &[("value", MARKER)],
                        &[GrantTarget::AllAgents],
                    )
                    .await;
            }
        }
        let execution = if case == "no person" {
            h.personless_execution
        } else {
            h.execution
        };

        let err = h.call(execution, &tool).await.expect_err(case);
        let refusal = err.refusal();
        assert_eq!(refusal.http_status, 403, "{case}");
        assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED", "{case}");
        assert_eq!(refusal.status, "policy_violation", "{case}");
        let (expected, needs) = if case == "no person" {
            (
                format!(
                    "This tool needs your own credential for '{SERVER}', and no person is recorded for this run."
                ),
                None,
            )
        } else {
            (
                crate::application::credential_service::no_profile_names_sentence(SERVER),
                Some(crate::domain::seal_session::RefusalNeeds::profile(None)),
            )
        };
        assert_eq!(refusal.message, expected, "{case}");
        // Zaru ADR-0070 D1 (b), Trigger 1 (d): a run with no person is not a
        // missing connection and carries no `needs`; a run that named
        // nothing needs a profile (Zaru ADR-0071 D1 (e)).
        assert_eq!(refusal.needs, needs, "{case}: its needs");
        assert!(
            matches!(shown(&err), SealSessionError::NotFound(_)),
            "{case}: the inner loop is shown {:?}",
            shown(&err)
        );
        let received = stub.received.lock().unwrap();
        assert!(
            received.tools.is_empty() && received.lists.is_empty() && received.workflows.is_empty(),
            "{case}: a request reached the gateway"
        );
    }
}

/// H1: an `OAuth2` binding whose access token is within 60 seconds of its
/// expiry is refreshed by the credential service's own `access_token_for`
/// before the call, and the call carries the fresh token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oauth_binding_near_expiry_is_refreshed_before_the_call() {
    let mut provider = mockito::Server::new_async().await;
    let refresh = provider
        .mock("POST", "/token")
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("grant_type".into(), "refresh_token".into()),
            mockito::Matcher::UrlEncoded("refresh_token".into(), "Mk9-refresh".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(format!(
            r#"{{"access_token":"{MARKER}-fresh","token_type":"Bearer","expires_in":3600}}"#
        ))
        .expect(1)
        .create_async()
        .await;
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new(&format!("{}/token", provider.url()));
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339();
    let id = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::OAuth2,
            &[
                ("access_token", "Mk9-stale"),
                ("refresh_token", "Mk9-refresh"),
                ("expires_at", &expires_at),
            ],
            &[GrantTarget::AllAgents],
        )
        .await;
    h.choose(SERVER, id);

    h.call(h.execution, &format!("{SERVER}.pages.read"))
        .await
        .expect("the call is made");
    refresh.assert_async().await;
    {
        let received = stub.received.lock().unwrap();
        assert_eq!(
            received.tools[0].credential.as_ref().unwrap().value,
            format!("{MARKER}-fresh")
        );
    }
    assert_eq!(
        vault.stored(id).await["access_token"].expose(),
        format!("{MARKER}-fresh")
    );
}

/// H8: where the configured gateway address is plaintext, a call that would
/// carry a credential is refused with the internal class
/// `CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL`, and nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plaintext_gateway_address_never_carries_a_credential() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;
    let id = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;
    h.choose(SERVER, id);

    let err = h
        .call(h.execution, &format!("{SERVER}.pages.read"))
        .await
        .expect_err("refused");
    let refusal = err.refusal();
    assert_eq!(
        (refusal.http_status, refusal.code, refusal.internal),
        (503, "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL", true)
    );
    assert_eq!(refusal.message, "This tool is not available right now.");
    let received = stub.received.lock().unwrap();
    assert!(received.tools.is_empty() && received.lists.is_empty());
}

/// Seal conformance deviation 3: the agent's own security context applies
/// to a remote tool before the orchestrator calls the gateway (the gateway
/// applies only its `internal` context): a remote tool the context does not
/// allow is refused, and nothing is sent or resolved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_context_refuses_a_remote_tool_before_any_call() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["aegis.*"]).await;
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;

    let err = h
        .call(h.execution, &format!("{SERVER}.pages.read"))
        .await
        .expect_err("refused");
    assert_eq!(err.refusal().code, "TOOL_NOT_ALLOWED");
    let received = stub.received.lock().unwrap();
    assert!(received.tools.is_empty() && received.lists.is_empty());
}

/// ADR-126 with H7's `spec.tool_capabilities`: a remote tool an entry marks
/// `requires_approval` waits at the approval gate for its user's answer, and
/// the gateway is not called while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_tool_that_requires_approval_waits_for_its_user_before_any_call() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
        crate::domain::node_config::ToolCapabilityConfig {
            tool_pattern: format!("{SERVER}.*"),
            requires_approval: true,
            binding_argument: None,
            approval_summary: None,
            version_argument: None,
        },
    ]);
    let approvals = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(EventBus::new(64)),
        ),
    );
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        router,
        approvals: Some(approvals),
        ..Setup::gateway(&url)
    })
    .await;
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;

    let answer = h
        .call(h.execution, &format!("{SERVER}.pages.create"))
        .await
        .expect("the gate answers");
    assert!(
        answer.to_string().contains("approval"),
        "the gate's pending answer: {answer}"
    );
    let received = stub.received.lock().unwrap();
    assert!(received.tools.is_empty() && received.lists.is_empty());
}

/// H2, H8: the credential's value is in no log line the orchestrator writes
/// and in no error it answers, on a call that is made, a call the gateway
/// refuses, and a call refused for a plaintext channel.
#[test]
fn the_credential_is_in_no_log_line_and_no_error() {
    let (errors, logs) = crate::presentation::test_log_capture::capture_logs(async {
        let mut errors = Vec::new();
        for answer in [
            remote_result(),
            Answer::Refuse(
                tonic::Code::FailedPrecondition,
                Some("REMOTE_TOOL_ERROR"),
                "the server refused".to_string(),
            ),
        ] {
            let stub = StubGateway::new(vec![], answer);
            let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
            let vault = Vault::new("https://token.example.test/token");
            let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
            let id = vault
                .bind(
                    &h.tenant,
                    USER,
                    SERVER,
                    CredentialType::Secret,
                    &[("value", MARKER)],
                    &[GrantTarget::AllAgents],
                )
                .await;
            h.choose(SERVER, id);
            if let Err(e) = h.call(h.execution, &format!("{SERVER}.pages.read")).await {
                errors.push(format!("{e} {e:?} {:?}", e.refusal()));
            }
            assert_eq!(
                stub.received.lock().unwrap().tools[0]
                    .credential
                    .as_ref()
                    .unwrap()
                    .value,
                MARKER,
                "the credential reached the gateway"
            );
        }
        let stub = StubGateway::new(vec![], remote_result());
        let (url, _shutdown) = serve_plaintext(stub).await;
        let vault = Vault::new("https://token.example.test/token");
        let h = harness(Setup {
            credentials: Some(vault.service.clone()),
            remote_servers: vec![SERVER.to_string()],
            ..Setup::gateway(&url)
        })
        .await;
        let id = vault
            .bind(
                &h.tenant,
                USER,
                SERVER,
                CredentialType::Secret,
                &[("value", MARKER)],
                &[GrantTarget::AllAgents],
            )
            .await;
        h.choose(SERVER, id);
        let e = h
            .call(h.execution, &format!("{SERVER}.pages.read"))
            .await
            .expect_err("refused");
        errors.push(format!("{e} {e:?} {:?}", e.refusal()));
        errors
    });
    assert_eq!(errors.len(), 2);
    for error in &errors {
        assert!(
            !error.contains("Mk9-"),
            "an error carries the credential: {error}"
        );
    }
    assert!(!logs.is_empty(), "the capture saw the calls' log lines");
    assert!(!logs.contains("Mk9-"), "a log line carries the credential");
}

/// DEC-159 c3 (CLAUSE-272), ADR-164: in a team, a workflow the owner's
/// schedule starts applies a provider state unattended, with the owner's
/// connection. A member's update of that state is refused, and what the run
/// writes is the version the owner stored. A run a schedule starts carries
/// the schedule's person, as the run here does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unattended_apply_in_a_team_writes_what_its_owner_stored() {
    use crate::application::provider_state_service::ProviderStateService;
    use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
    use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
    use crate::domain::provider_state::InMemoryProviderStateRepository;
    use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
    use crate::domain::team::{Membership, MembershipRole, Team};
    use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution};
    use crate::infrastructure::repositories::{
        InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
    };
    use crate::presentation::tenant_middleware::tests::{InMemoryMembershipRepo, InMemoryTeamRepo};

    const MEMBER: &str = "user-2";
    const OWNERS_COLOR: &str = "d73a4a";
    const MEMBERS_COLOR: &str = "ffffff";
    const APPLY_LABELS: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: apply-labels
  version: "1.0.0"
spec:
  initial_state: APPLY
  states:
    APPLY:
      kind: Action
      action: provider_state_apply
      approval: unattended
      args:
        name: repo-labels
      transitions: []
"#;
    let manifest = |color: &str| {
        format!(
            "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: {{ name: repo-labels }}\nspec:\n  provider: labels\n  resources:\n    - {{ id: bug, kind: label, name: bug, color: {color} }}\n"
        )
    };

    let team = Team::provision(
        "Infrastructure".into(),
        USER.into(),
        crate::domain::tenancy::TenantTier::Business,
    )
    .expect("a team");
    let tenant = team.tenant_id.clone();
    let memberships = Arc::new(InMemoryMembershipRepo::default());
    for (person, role) in [
        (USER, MembershipRole::Owner),
        (MEMBER, MembershipRole::Member),
    ] {
        memberships.insert(Membership::new_active(team.id, person.into(), role));
    }
    let teams = Arc::new(InMemoryTeamRepo::default());
    teams.insert(team);

    // The server holds the label in a color nobody declared.
    let stub = StubGateway::new(
        vec![],
        Answer::Result(
            r#"{"content":[{"type":"text","text":"{\"name\":\"bug\",\"color\":\"000000\"}"}],"isError":false}"#
                .to_string(),
        ),
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        approvals: Some(approval_store().0),
        tenant: Some(tenant.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    let connection = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;

    let states = Arc::new(ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(
            Vec::new(),
        )),
    ));
    let labels = serde_json::from_value(json!({
        "name": "labels", "server": SERVER,
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["name"],
                    "read": "get_label", "create": "create_label", "update": "update_label" }],
    }))
    .unwrap();
    states.save_provider(&tenant, labels, USER).await.unwrap();

    let mut workflow =
        crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(APPLY_LABELS)
            .expect("the manifest parses");
    workflow.tenant_id = tenant.clone();
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    WorkflowRepository::save_for_tenant(workflows.as_ref(), &tenant, &workflow)
        .await
        .unwrap();
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let service = h
        .service
        .with_teams(teams, memberships)
        .with_provider_state_service(states.clone())
        .with_workflow_repository(workflows)
        .with_workflow_execution_repo(runs.clone());

    let mut answers = Vec::new();
    for (person, tool, color) in [
        (USER, "aegis.provider_state.create", OWNERS_COLOR),
        (MEMBER, "aegis.provider_state.update", MEMBERS_COLOR),
    ] {
        let identity = UserIdentity {
            sub: person.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::for_consumer_user(person).unwrap(),
            },
        };
        let scope = TenantScope::new(tenant.clone(), identity.identity_kind.clone());
        let mut args = json!({ "name": "repo-labels", "manifest_yaml": manifest(color) });
        match service
            .invoke_aegis_provider_state_tool(
                tool,
                &mut args,
                ExecutionId::new(),
                AgentId::new(),
                Some(&identity),
                &scope,
                None,
            )
            .await
        {
            Ok(ToolInvocationResult::Direct(answer)) => answers.push(answer),
            other => panic!("{tool} answered {other:?}"),
        }
    }

    let now = chrono::Utc::now();
    let run = WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: workflow.id,
        tenant_id: tenant.clone(),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("APPLY").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({ "contexts": { SERVER: connection.0.to_string() } }),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(USER.to_string()),
        initiating_identity_kind: None,
        security_context_name: "zaru-business".to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    };
    WorkflowExecutionRepository::save_for_tenant(runs.as_ref(), &tenant, &run)
        .await
        .unwrap();
    let applied = service
        .run_host_action(
            &tenant,
            run.id.0,
            Some("APPLY"),
            "provider_state_apply",
            r#"{"name":"repo-labels"}"#,
        )
        .await;

    // The run read the label and wrote the owner's color, and nothing else.
    assert!(applied.ok, "{:?}: {}", applied.sentence, applied.result);
    let received = stub.received.lock().unwrap();
    let sent: Vec<(&str, Value)> = received
        .tools
        .iter()
        .map(|call| {
            (
                call.tool.as_str(),
                serde_json::from_str(&call.arguments_json).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            ("get_label", json!({ "name": "bug" })),
            (
                "update_label",
                json!({ "name": "bug", "color": OWNERS_COLOR }),
            ),
        ]
    );
    assert_eq!(applied.result["version"], 1, "{}", applied.result);
    assert_eq!(answers[0]["provider_state"]["version"], 1, "{}", answers[0]);
    assert!(
        answers[1]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("only the team's owner or an admin"),
        "{}",
        answers[1]
    );
}

/// DEC-159 c3 (CLAUSE-272): a provider state's plan and apply present the
/// person's credential to the server, and what they answer (the run's
/// record of each resource, its error texts included), the stored manifest
/// and the log lines do not carry it.
#[test]
fn a_provider_states_run_record_and_errors_carry_no_credential() {
    use crate::application::provider_state_service::ProviderStateService;
    use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
    use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
    use crate::domain::provider_state::InMemoryProviderStateRepository;
    let (records, logs) = crate::presentation::test_log_capture::capture_logs(async {
        let mut records = Vec::new();
        for answer in [
            Answer::Refuse(
                tonic::Code::FailedPrecondition,
                Some("REMOTE_TOOL_ERROR"),
                "the server refused".to_string(),
            ),
            Answer::Result(
                r#"{"content":[{"type":"text","text":"no access"}],"isError":true}"#.to_string(),
            ),
            Answer::Result(
                r#"{"content":[{"type":"text","text":"{\"name\":\"bug\",\"color\":\"000000\"}"}],"isError":false}"#
                    .to_string(),
            ),
        ] {
            let stub = StubGateway::new(vec![], answer);
            let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
            let vault = Vault::new("https://token.example.test/token");
            let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
            let id = vault
                .bind(
                    &h.tenant,
                    USER,
                    SERVER,
                    CredentialType::Secret,
                    &[("value", MARKER)],
                    &[],
                )
                .await;
            h.choose(SERVER, id);
            // The platform's: a workspace's own is planned with calls only
            // once a person confirmed its reads.
            let labels = serde_json::from_value(json!({
                "name": "labels", "server": SERVER,
                "kinds": [{ "kind": "label", "mode": "tools", "identity": ["name"],
                            "read": "get_label", "create": "create_label" }],
            }))
            .unwrap();
            let states = Arc::new(ProviderStateService::new(
                Arc::new(InMemoryProviderStateRepository::default()),
                Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                    labels,
                ])),
            ));
            let manifest = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: repo-labels }\nspec:\n  provider: labels\n  resources:\n    - { id: bug, kind: label, name: bug, color: d73a4a }\n";
            states.register(&h.tenant, manifest, USER).await.unwrap();
            let service = h.service.with_provider_state_service(states);
            let person = UserIdentity {
                sub: USER.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: h.tenant.clone(),
                },
            };
            let scope = TenantScope::new(h.tenant.clone(), person.identity_kind.clone());
            for tool in [
                "aegis.provider_state.plan",
                "aegis.provider_state.apply",
                "aegis.provider_state.get",
            ] {
                let mut args = json!({ "name": "repo-labels" });
                match service
                    .invoke_aegis_provider_state_tool(
                        tool,
                        &mut args,
                        h.execution,
                        h.agent_id,
                        Some(&person),
                        &scope,
                        None,
                    )
                    .await
                {
                    Ok(ToolInvocationResult::Direct(record)) => records.push(record),
                    other => panic!("{tool} answered {other:?}"),
                }
            }
            let received = stub.received.lock().unwrap();
            assert_eq!(received.tools.len(), 2, "the plan's read and the apply's");
            for call in &received.tools {
                assert_eq!(
                    call.credential.as_ref().unwrap().value,
                    MARKER,
                    "the credential reached the gateway"
                );
            }
        }
        records
    });
    assert_eq!(records.len(), 9);
    // The refused and the failed calls are recorded as failures.
    for failed in [&records[0], &records[1], &records[3], &records[4]] {
        assert_eq!(failed["resources"][0]["status"], "failed", "{failed}");
    }
    for record in &records {
        assert!(
            !record.to_string().contains("Mk9-"),
            "a record carries the credential: {record}"
        );
    }
    assert!(!logs.contains("Mk9-"), "a log line carries the credential");
}

// ---------------------------------------------------------------------------
// G5, H4: the tools a user's agent sees
// ---------------------------------------------------------------------------

/// The names in a tool list.
fn names(tools: &[crate::infrastructure::tool_router::ToolMetadata]) -> Vec<String> {
    let mut names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

/// A run's agent sees the `<server>.<tool>` tools of a server whose binding
/// of its person's the run chose, listed by the gateway with that person's
/// credential; a run of another person, or of no person, does not, and
/// nothing of the first person's reaches the gateway for it; the agent's
/// security context still filters the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_users_agent_lists_the_tools_of_the_servers_its_run_chose() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let declared = vec!["ext.lookup", "notes-1.lookup"];
    let h = harness(Setup {
        agent_tools: declared.clone(),
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;
    let id = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::Agent {
                agent_id: h.agent_id,
            }],
        )
        .await;
    h.choose(SERVER, id);

    let mine = h
        .service
        .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .unwrap();
    assert_eq!(names(&mine), vec!["ext.lookup", "notes-1.lookup"]);
    {
        let received = stub.received.lock().unwrap();
        let listing = received.lists.last().unwrap();
        assert_eq!(listing.tenant_id, h.tenant.as_str());
        assert_eq!(listing.acting.as_ref().unwrap().user_id, USER);
        assert_eq!(listing.bound_servers.len(), 1);
        assert_eq!(listing.bound_servers[0].server, SERVER);
        assert_eq!(
            listing.bound_servers[0].credential.as_ref().unwrap().value,
            MARKER
        );
    }

    for (execution, who) in [
        (h.other_users_execution, "user-2"),
        (h.personless_execution, ""),
    ] {
        let theirs = h
            .service
            .get_available_tools_for_agent_run(&h.tenant, h.agent_id, execution, CONTEXT)
            .await
            .unwrap();
        assert_eq!(names(&theirs), vec!["ext.lookup"], "{who:?}");
        let received = stub.received.lock().unwrap();
        let listing = received.lists.last().unwrap();
        assert_eq!(listing.acting.as_ref().unwrap().user_id, who);
        assert!(listing.bound_servers.is_empty(), "{who:?}");
    }

    let narrow = harness(Setup {
        agent_tools: declared,
        context_patterns: vec!["ext.*"],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;
    let id = vault
        .bind(
            &narrow.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;
    narrow.choose(SERVER, id);
    let filtered = narrow
        .service
        .get_available_tools_for_agent_run(
            &narrow.tenant,
            narrow.agent_id,
            narrow.execution,
            CONTEXT,
        )
        .await
        .unwrap();
    assert_eq!(names(&filtered), vec!["ext.lookup"]);
}

/// The node-wide list, the one the unauthenticated `GET /v1/seal/tools`
/// answers, names no user and carries no credential, so no person's remote
/// tool is ever in it; and over a plaintext channel an agent's run lists no
/// remote server's tools and sends no credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_persons_remote_tools_are_in_the_node_wide_list_or_listed_over_plaintext() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        agent_tools: vec!["ext.lookup", "notes-1.lookup"],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;

    let node_wide = h.service.get_available_tools().await.unwrap();
    assert!(node_wide.iter().all(|t| t.name != "notes-1.lookup"));
    {
        let received = stub.received.lock().unwrap();
        let listing = received.lists.last().unwrap();
        assert!(listing.acting.is_none() && listing.bound_servers.is_empty());
    }

    let plain_stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (plain_url, _plain_shutdown) = serve_plaintext(plain_stub.clone()).await;
    let plain = harness(Setup {
        agent_tools: vec!["ext.lookup", "notes-1.lookup"],
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&plain_url)
    })
    .await;
    vault
        .bind(
            &plain.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let listed_plain = plain
        .service
        .get_available_tools_for_agent_run(&plain.tenant, plain.agent_id, plain.execution, CONTEXT)
        .await
        .unwrap();
    assert_eq!(names(&listed_plain), vec!["ext.lookup"]);
    let received = plain_stub.received.lock().unwrap();
    assert!(received.lists.last().unwrap().bound_servers.is_empty());
}

// ---------------------------------------------------------------------------
// The wiring: `seal_gateway` as the daemon configures it, through the route
// ---------------------------------------------------------------------------

/// A SEAL envelope as `POST /v1/seal/invoke` hands it to `invoke_tool`; the
/// signature is not what these tests are about.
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

/// Counts every credential lookup, answering none.
#[derive(Default)]
struct CountedCredentials(std::sync::atomic::AtomicUsize);

#[async_trait]
impl crate::application::credential_service::ToolCredentialSource for CountedCredentials {
    async fn tool_server_credential(
        &self,
        _: &crate::application::credential_service::ToolCallActor<'_>,
        _: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }
}

/// `seal_gateway` as a node configures it.
fn gateway_config(
    url: &str,
    ca: Option<&std::path::Path>,
    servers: &[&str],
) -> crate::domain::node_config::SealGatewayConfig {
    crate::domain::node_config::SealGatewayConfig {
        url: SensitiveUrl::new(url),
        ca_cert_path: ca.map(std::path::Path::to_path_buf),
        remote_servers: servers.iter().map(|s| s.to_string()).collect(),
    }
}

impl Harness {
    /// The gateway part of the service wired from `config`, the one way the
    /// daemon wires it.
    fn configured(
        mut self,
        config: Option<&crate::domain::node_config::SealGatewayConfig>,
        credentials: Option<Arc<dyn crate::application::credential_service::ToolCredentialSource>>,
    ) -> Self {
        self.service = self
            .service
            .with_seal_gateway_config(config, credentials)
            .expect("the configuration wires");
        self
    }

    /// A session as `/v1/seal/attest` binds it for `USER` through the Zaru
    /// MCP server: the user's tenant and subject, a random agent id (a
    /// chat session has no agent of its own), the test's context.
    async fn session(&self) -> String {
        self.session_attested_by(crate::domain::seal_session::AttestingCredential::ApiKey {
            profile: None,
        })
        .await
    }

    /// [`Self::session`], attested by the person's own session token
    /// (Zaru ADR-0071 D1 (c)): outside a turn's choice, the person's own
    /// session reaches their newest binding (Zaru ADR-0069 D4, ADR-0071 D2).
    async fn interactive_session(&self) -> String {
        self.session_attested_by(crate::domain::seal_session::AttestingCredential::Interactive)
            .await
    }

    /// [`Self::session`], attested by `credential`.
    async fn session_attested_by(
        &self,
        credential: crate::domain::seal_session::AttestingCredential,
    ) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = crate::domain::seal_session::SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![],
            token.clone(),
            security_context(&["*"]),
            self.tenant.clone(),
        )
        .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
        .with_attesting_credential(credential);
        self.sessions.save(session).await.unwrap();
        token
    }

    /// One `tools/call` through `invoke_tool`, what the invoke route calls.
    async fn route(&self, token: &str, tool: &str) -> Result<Value, SealSessionError> {
        self.service
            .invoke_tool(&RouteEnvelope {
                token: token.to_string().into(),
                tool: tool.to_string(),
                args: json!({"query": "q"}),
                nonce: uuid::Uuid::new_v4().to_string(),
            })
            .await
    }
}

/// The wiring, configured: `seal_gateway` with an `https` gateway, its CA
/// and `remote_servers: [SERVER]` reaches the gateway through the invoke
/// route with the user's credential over TLS, and answers the server's
/// result unchanged. Nothing but the configuration wires the CA, the
/// servers and the credential source here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_configured_gateway_takes_a_granted_users_call_through_the_route() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup::gateway(&url)).await.configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;

    let token = h.interactive_session().await;
    let value = h
        .route(&token, &format!("{SERVER}.pages.read"))
        .await
        .expect("the call is made");
    assert_eq!(
        value,
        json!({"content":[{"type":"text","text":"page"}],"isError":false})
    );
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1, "one InvokeTool");
    let call = &received.tools[0];
    assert_eq!(
        (call.server.as_str(), call.tool.as_str()),
        (SERVER, "pages.read")
    );
    assert_eq!(call.acting.as_ref().unwrap().user_id, USER);
    assert_eq!(call.credential.as_ref().unwrap().value, MARKER);
}

/// Zaru ADR-0069 D4, Trigger 1 (c): a call through the route with no
/// execution record and no choice, on the person's own session token,
/// carries the person's newest active binding for the server, though no grant
/// names the session's agent; an older one of theirs and another person's
/// newer one are never carried. The same call on an API key with no profile
/// (a remote client acting as its person) carries none and is refused with
/// the key sentence (Zaru ADR-0071 D1, D3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c_a_route_call_with_no_choice_carries_the_persons_newest_binding_with_no_grant() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup::gateway(&url)).await.configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    // Granted to one named agent, not to the session's.
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", "Mk22-older-binding")],
            &[GrantTarget::Agent {
                agent_id: AgentId::new(),
            }],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    vault
        .bind(
            &h.tenant,
            "someone-else",
            SERVER,
            CredentialType::Secret,
            &[("value", "Mk22-another-persons-binding")],
            &[GrantTarget::AllAgents],
        )
        .await;

    let key = h.session().await;
    let refusal = h
        .route(&key, &format!("{SERVER}.pages.read"))
        .await
        .expect_err("a key with no profile reaches no binding")
        .refusal();
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        (
            "CREDENTIAL_BINDING_REQUIRED",
            crate::application::credential_service::KEY_REACHES_NONE
        )
    );
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "the key's call reached the gateway"
    );

    let token = h.interactive_session().await;
    let value = h
        .route(&token, &format!("{SERVER}.pages.read"))
        .await
        .expect("the call is made");
    assert_eq!(
        value,
        json!({"content":[{"type":"text","text":"page"}],"isError":false})
    );
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1, "one InvokeTool");
    assert_eq!(received.tools[0].acting.as_ref().unwrap().user_id, USER);
    assert_eq!(
        received.tools[0].credential.as_ref().unwrap().value,
        MARKER,
        "the call did not carry the person's newest active binding"
    );
}

/// The two components name a server once each, and the names must match:
/// the orchestrator's `seal_gateway.remote_servers` and the gateway's
/// `spec.mcp_servers[].name`. A server the orchestrator names and the
/// gateway does not register is answered by the gateway's own refusal
/// (`aegis-seal-gateway` `cc0db0f` `remote_mcp/mod.rs` 173-180: NOT_FOUND,
/// "Not found: server '<name>'."), relayed as 404 with that reason. A server
/// the gateway registers and the orchestrator does not name is never sent a
/// credential: its tool is looked up in the gateway's tenant list, which
/// lists a remote server only for a user who holds a binding, and answered
/// 404 "Not found: tool '<name>'.", nothing invoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mismatched_server_names_are_refused_with_the_reason() {
    let stub = StubGateway::new(
        vec![],
        Answer::Refuse(
            tonic::Code::NotFound,
            Some("NOT_FOUND"),
            format!("Not found: server '{SERVER}'."),
        ),
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup::gateway(&url)).await.configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let token = h.interactive_session().await;

    // Named here, not registered there.
    let error = h
        .route(&token, &format!("{SERVER}.pages.read"))
        .await
        .expect_err("refused");
    let refusal = error.refusal();
    assert_eq!((refusal.http_status, refusal.code), (404, "NOT_FOUND"));
    assert_eq!(refusal.message, format!("Not found: server '{SERVER}'."));

    // Registered there, not named here.
    let error = h
        .route(&token, "unnamed-server.pages.read")
        .await
        .expect_err("refused");
    let refusal = error.refusal();
    assert_eq!((refusal.http_status, refusal.code), (404, "NOT_FOUND"));
    assert_eq!(
        refusal.message,
        "Not found: tool 'unnamed-server.pages.read'."
    );
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1, "only the named server was called");
    assert_eq!(received.lists.len(), 1, "the unnamed one was looked up");
    assert!(
        received.lists[0].bound_servers.is_empty(),
        "no credential rode the lookup"
    );
}

/// With no `seal_gateway` (production today) the wiring changes nothing:
/// a tool no builtin serves is answered 404 as before, no credential is
/// looked up, nothing dials.
#[tokio::test]
async fn without_a_gateway_the_wiring_changes_nothing() {
    let credentials = Arc::new(CountedCredentials::default());
    let mut setup = Setup::gateway("unused");
    setup.gateway_url = None;
    let h = harness(setup)
        .await
        .configured(None, Some(credentials.clone()));
    let token = h.session().await;
    let error = h
        .route(&token, &format!("{SERVER}.pages.read"))
        .await
        .expect_err("not found");
    let refusal = error.refusal();
    assert_eq!((refusal.http_status, refusal.code), (404, "NOT_FOUND"));
    assert_eq!(
        refusal.message,
        format!("Not found: tool '{SERVER}.pages.read'.")
    );
    assert_eq!(
        credentials.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no credential was looked up"
    );
}

/// What the daemon does not start with, each with its reason: a CA file it
/// cannot read, a server name the gateway could not register, and remote
/// servers on a node with no credential store.
#[tokio::test]
async fn a_gateway_configuration_that_cannot_work_is_refused_with_the_reason() {
    let url = "https://aegis-seal-gateway:50055";
    let credentials: Arc<dyn crate::application::credential_service::ToolCredentialSource> =
        Arc::new(CountedCredentials::default());
    for (config, credentials, reason) in [
        (
            gateway_config(
                url,
                Some(std::path::Path::new("/nonexistent/aegis-wiring-ca.crt")),
                &[SERVER],
            ),
            Some(credentials.clone()),
            "seal_gateway.ca_cert_path",
        ),
        (
            gateway_config(url, None, &["nuclear.notes"]),
            Some(credentials.clone()),
            "seal_gateway.remote_servers",
        ),
        (
            gateway_config(url, None, &[SERVER]),
            None,
            "no credential store",
        ),
    ] {
        let error = harness(Setup::gateway(url))
            .await
            .service
            .with_seal_gateway_config(Some(&config), credentials)
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

// ---------------------------------------------------------------------------
// The inner loop: an agent's run sees and calls its person's remote tools
// ---------------------------------------------------------------------------

/// A model that records the tools each turn offers it, calls `call` once,
/// then answers.
struct ScriptedModel {
    call: String,
    offered: StdMutex<Vec<Vec<crate::domain::llm::ToolSchema>>>,
}

#[async_trait]
impl crate::domain::llm::LLMProvider for ScriptedModel {
    async fn generate(
        &self,
        _: &str,
        _: &crate::domain::llm::GenerationOptions,
    ) -> Result<crate::domain::llm::GenerationResponse, crate::domain::llm::LLMError> {
        unimplemented!("not used by the inner loop")
    }
    async fn generate_chat(
        &self,
        messages: &[crate::domain::llm::ChatMessage],
        tools: &[crate::domain::llm::ToolSchema],
        _: &crate::domain::llm::GenerationOptions,
    ) -> Result<crate::domain::llm::ChatResponse, crate::domain::llm::LLMError> {
        self.offered.lock().unwrap().push(tools.to_vec());
        if messages.iter().any(|m| m.role == "tool") {
            return Ok(crate::domain::llm::ChatResponse::FinalText(
                crate::domain::llm::GenerationResponse {
                    text: "done".to_string(),
                    usage: Default::default(),
                    provider: "scripted".to_string(),
                    model: "scripted".to_string(),
                    finish_reason: crate::domain::llm::FinishReason::Stop,
                },
            ));
        }
        Ok(crate::domain::llm::ChatResponse::ToolCalls {
            calls: vec![crate::domain::llm::ChatToolCall {
                id: "call-1".to_string(),
                name: self.call.clone(),
                arguments: json!({"query": "q"}),
            }],
            usage: Default::default(),
        })
    }
    async fn health_check(&self) -> Result<(), crate::domain::llm::LLMError> {
        Ok(())
    }
}

/// One run of `h`'s agent in `h.execution` through the inner loop, its
/// model calling `call`: the tools each turn offered, and the conversation.
async fn run_inner_loop(
    h: Harness,
    call: &str,
) -> (
    Vec<Vec<crate::domain::llm::ToolSchema>>,
    Vec<crate::domain::dispatch::ConversationMessage>,
) {
    let model = Arc::new(ScriptedModel {
        call: call.to_string(),
        offered: StdMutex::new(Vec::new()),
    });
    let registry = crate::infrastructure::llm::registry::ProviderRegistry::new_for_test(
        model.clone(),
        None,
        1,
        0,
    );
    let inner_loop = crate::application::inner_loop_service::InnerLoopService::new(
        Arc::new(h.service),
        h.executions.clone(),
        Arc::new(registry),
    );
    let answer = inner_loop
        .handle_agent_message(crate::domain::dispatch::AgentMessage::Generate {
            agent_id: h.agent_id.to_string(),
            execution_id: h.execution.to_string(),
            iteration_number: 1,
            prompt: "look it up".to_string(),
            messages: Vec::new(),
            model_alias: "default".to_string(),
        })
        .await
        .expect("the run ends");
    let crate::domain::dispatch::OrchestratorMessage::Final { conversation, .. } = answer else {
        panic!("the run ends with its answer: {answer:?}");
    };
    let offered = model.offered.lock().unwrap().clone();
    (offered, conversation)
}

fn schema_names(tools: &[crate::domain::llm::ToolSchema]) -> Vec<String> {
    let mut names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

/// AEGIS ADR-132 G5, H4 end to end: an agent's run is offered the
/// `<server>.<tool>` tools of the servers whose bindings its run chose,
/// calls one, and the call reaches the gateway with the person's credential;
/// the result is the tool message the model reads next. Every tool it was
/// offered before (a builtin, a gateway workflow) is offered unchanged
/// (ADR-035 R7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_run_lists_and_calls_its_chosen_remote_tool() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        agent_tools: vec!["aegis.schema.get", "ext.lookup", "notes-1.lookup"],
        ..Setup::gateway(&url)
    })
    .await
    .configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    let id = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::Agent {
                agent_id: h.agent_id,
            }],
        )
        .await;
    h.choose(SERVER, id);
    let before = h
        .service
        .get_available_tools_for_agent_in_context(&h.tenant, h.agent_id, CONTEXT)
        .await
        .unwrap();
    assert_eq!(names(&before), vec!["aegis.schema.get", "ext.lookup"]);

    let (offered, conversation) = run_inner_loop(h, "notes-1.lookup").await;
    assert_eq!(
        schema_names(&offered[0]),
        vec!["aegis.schema.get", "ext.lookup", "notes-1.lookup"]
    );
    for tool in &before {
        let shown = offered[0]
            .iter()
            .find(|t| t.name == tool.name)
            .expect("offered");
        assert_eq!(
            (&shown.description, &shown.parameters),
            (&tool.description, &tool.input_schema),
            "{} is offered as before",
            tool.name
        );
    }
    {
        let received = stub.received.lock().unwrap();
        assert_eq!(received.tools.len(), 1, "one InvokeTool");
        let call = &received.tools[0];
        assert_eq!(
            (call.server.as_str(), call.tool.as_str()),
            (SERVER, "lookup")
        );
        assert_eq!(call.acting.as_ref().unwrap().user_id, USER);
        assert_eq!(call.credential.as_ref().unwrap().value, MARKER);
    }
    let result = conversation
        .iter()
        .find(|m| m.role == "tool")
        .expect("the tool's result is in the conversation");
    assert_eq!(
        serde_json::from_str::<Value>(&result.content).unwrap(),
        json!({"content":[{"type":"text","text":"page"}],"isError":false})
    );
}

/// A run that named no binding (its person's binding granted to another
/// agent) is not offered the server's tools, and a call of one anyway is
/// refused before any dial (Zaru ADR-0071 D1):
/// the gateway receives no InvokeTool, and the model reads that the tool
/// was not run, with the refusal's own sentence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_naming_no_binding_is_not_offered_the_remote_tool_and_its_call_is_refused_before_any_dial(
) {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        agent_tools: vec!["aegis.schema.get", "notes-1.lookup"],
        ..Setup::gateway(&url)
    })
    .await
    .configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::Agent {
                agent_id: AgentId::new(),
            }],
        )
        .await;

    let (offered, conversation) = run_inner_loop(h, "notes-1.lookup").await;
    assert_eq!(schema_names(&offered[0]), vec!["aegis.schema.get"]);
    let received = stub.received.lock().unwrap();
    assert!(received.tools.is_empty(), "nothing was invoked");
    assert!(
        received.lists.iter().all(|l| l.bound_servers.is_empty()),
        "no credential rode a listing"
    );
    let result = conversation
        .iter()
        .find(|m| m.role == "tool")
        .expect("the refusal is in the conversation");
    assert_eq!(
        result.content,
        "Tool 'notes-1.lookup' was not run: Not found: This run has no profile that names your notes-1. Choose a profile that names it, then start the run again."
    );
}

/// With no `seal_gateway` an agent's run is offered exactly what its
/// context list offered before the inner loop asked for the run's own list
/// (ADR-035 R7), each tool with its description and schema.
#[tokio::test]
async fn without_a_gateway_an_agents_run_is_offered_what_it_was_offered_before() {
    let mut setup = Setup::gateway("unused");
    setup.gateway_url = None;
    setup.agent_tools = vec!["aegis.schema.get", "fs.read", "notes-1.lookup"];
    let h = harness(setup).await.configured(None, None);
    let before = h
        .service
        .get_available_tools_for_agent_in_context(&h.tenant, h.agent_id, CONTEXT)
        .await
        .unwrap();
    assert_eq!(names(&before), vec!["aegis.schema.get", "fs.read"]);
    let (offered, _) = run_inner_loop(h, "aegis.schema.get").await;
    let as_offered: Vec<(String, String, Value)> = before
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                t.description.clone(),
                t.input_schema.clone(),
            )
        })
        .collect();
    let mut shown: Vec<(String, String, Value)> = offered[0]
        .iter()
        .map(|t| (t.name.clone(), t.description.clone(), t.parameters.clone()))
        .collect();
    shown.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = as_offered;
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(shown, expected);
}

// ---------------------------------------------------------------------------
// A remote server's token grounded through the gateway (ADR-132 (7a) S2, B1)
// ---------------------------------------------------------------------------

/// The `tools/call` result of `cortex.ground` whose token reaches one
/// instance, as Carbon Forge answers it: the payload as the text of the
/// first content item.
fn grounding_result(instances: &[(&str, &str)]) -> Answer {
    let payload = json!({
        "instance": {"id": "root-id", "slug": "main"},
        "you": {
            "currentWorkspace": null,
            "instances": instances
                .iter()
                .map(|(id, slug)| json!({"id": id, "slug": slug, "name": slug, "role": "member"}))
                .collect::<Vec<_>>(),
        },
    });
    Answer::Result(json!({"content": [{"type": "text", "text": payload.to_string()}]}).to_string())
}

/// The credential service of `vault`, handed `service` as its grounding of
/// the remote server `SERVER`, as the daemon hands it.
fn grounded_by(vault: &Vault, service: &Arc<ToolInvocationService>) {
    let weak = Arc::downgrade(service);
    let weak: std::sync::Weak<dyn crate::application::credential_service::RemoteServerGrounding> =
        weak;
    assert!(vault.service.set_remote_grounding(
        weak,
        vec![crate::domain::node_config::RemoteServer::grounded_with(
            SERVER,
            "cortex.ground"
        )]
    ));
}

fn store_command(tenant: &TenantId) -> crate::application::credential_service::StoreApiKeyCommand {
    crate::application::credential_service::StoreApiKeyCommand {
        owner_user_id: USER.to_string(),
        tenant_id: tenant.clone(),
        provider: CredentialProvider::new(SERVER),
        label: "Work instance".to_string(),
        scope: CredentialScope::Personal,
        api_key_value: SensitiveString::new(MARKER),
        credential_type: CredentialType::Secret,
    }
}

/// B1: a token being stored is grounded by the gateway's `InvokeTool` of
/// `cortex.ground`, arguments `{}`, the token as the credential and its
/// owner as the acting identity, over TLS; the payload in the result's text
/// gives the binding its reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_token_is_grounded_through_invoke_tool_and_its_reach_recorded() {
    use crate::application::credential_service::CredentialManagementService;
    let stub = StubGateway::new(vec![], grounding_result(&[("inst-play2-id", "play2")]));
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let tenant = h.tenant.clone();
    let service = Arc::new(h.service);
    grounded_by(&vault, &service);

    let id = vault
        .service
        .store_api_key(store_command(&tenant))
        .await
        .expect("stored");

    let binding = vault.bindings.find_by_id(&id).await.unwrap().unwrap();
    let reach = binding.metadata.reach.expect("reach recorded");
    println!("reach {}", serde_json::to_value(&reach).unwrap());
    assert_eq!(reach.kind, crate::domain::credential::ReachKind::Instance);
    assert_eq!(reach.instance_slug.as_deref(), Some("play2"));
    assert_eq!(reach.instance_id.as_deref(), Some("inst-play2-id"));
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    let call = &received.tools[0];
    assert_eq!(
        (call.server.as_str(), call.tool.as_str()),
        (SERVER, "cortex.ground")
    );
    assert_eq!(call.arguments_json, "{}");
    assert_eq!(call.tenant_id, tenant.as_str());
    let acting = call.acting.as_ref().expect("acting identity");
    assert_eq!(
        (
            acting.user_id.as_str(),
            acting.agent_id.as_str(),
            acting.workflow_id.as_str()
        ),
        (USER, "", "")
    );
    let credential = call.credential.as_ref().expect("credential");
    assert_eq!(credential.kind, CredentialKind::BearerToken as i32);
    assert_eq!(credential.value, MARKER);
}

/// B5: the gateway's refusal of the grounding (a 401 from the server is
/// `CREDENTIAL_REJECTED` on this path) is the store's refusal with that code
/// and sentence; nothing is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_refusal_of_the_grounding_stores_nothing() {
    use crate::application::credential_service::{CredentialError, CredentialManagementService};
    let stub = StubGateway::new(
        vec![],
        Answer::Refuse(
            tonic::Code::PermissionDenied,
            Some("CREDENTIAL_REJECTED"),
            format!("The '{SERVER}' server refused your stored credential."),
        ),
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let tenant = h.tenant.clone();
    let service = Arc::new(h.service);
    grounded_by(&vault, &service);

    let err = vault
        .service
        .store_api_key(store_command(&tenant))
        .await
        .expect_err("refused");
    println!("refusal {err}");
    assert_eq!(
        err.to_string(),
        format!(
            "The token was not stored: grounding it at the remote server '{SERVER}' was refused \
             (CREDENTIAL_REJECTED): The '{SERVER}' server refused your stored credential."
        )
    );
    assert!(matches!(
        err.downcast_ref::<CredentialError>(),
        Some(CredentialError::ReachRefused { .. })
    ));
    assert!(
        vault.bindings.0.read().await.is_empty(),
        "a binding was stored"
    );
    assert_eq!(stub.received.lock().unwrap().tools.len(), 1);
}

/// AEGIS ADR-136 G14, G14b: a `github` token being stored is grounded by
/// the gateway's `InvokeTool` of the server's own grounding tool, `get_me`
/// (arguments `{}`, the token as the credential, its owner as the acting
/// identity, over TLS), never `cortex.ground`; the `login` in the result's
/// text gives the binding its account reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_github_token_is_grounded_with_get_me_and_its_account_recorded() {
    use crate::application::credential_service::CredentialManagementService;
    use crate::domain::node_config::RemoteServer;
    const GITHUB: &str = "github";
    let get_me = json!({"login": "octo-person", "id": 4242});
    let stub = StubGateway::new(
        vec![],
        Answer::Result(
            json!({"content": [{"type": "text", "text": get_me.to_string()}]}).to_string(),
        ),
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let tenant = h.tenant.clone();
    let service = Arc::new(h.service);
    let weak = Arc::downgrade(&service);
    let weak: std::sync::Weak<dyn crate::application::credential_service::RemoteServerGrounding> =
        weak;
    assert!(vault.service.set_remote_grounding(
        weak,
        vec![
            RemoteServer::grounded_with(SERVER, "cortex.ground"),
            RemoteServer::grounded_with(GITHUB, "get_me"),
        ]
    ));

    let stored = vault
        .service
        .store_api_key(crate::application::credential_service::StoreApiKeyCommand {
            provider: CredentialProvider::new(GITHUB),
            label: "Work GitHub".to_string(),
            ..store_command(&tenant)
        })
        .await;

    {
        let received = stub.received.lock().unwrap();
        let asked: Vec<(&str, &str)> = received
            .tools
            .iter()
            .map(|call| (call.server.as_str(), call.tool.as_str()))
            .collect();
        println!("grounding calls {asked:?}");
        assert_eq!(
            asked,
            vec![(GITHUB, "get_me")],
            "the github token was not grounded with get_me"
        );
        let call = &received.tools[0];
        assert_eq!(call.arguments_json, "{}");
        assert_eq!(call.tenant_id, tenant.as_str());
        assert_eq!(call.acting.as_ref().map(|a| a.user_id.as_str()), Some(USER));
        let credential = call.credential.as_ref().expect("credential");
        assert_eq!(credential.kind, CredentialKind::BearerToken as i32);
        assert_eq!(credential.value, MARKER);
    }
    let id = stored.expect("stored");
    let binding = vault.bindings.find_by_id(&id).await.unwrap().unwrap();
    let reach = binding.metadata.reach.expect("reach recorded");
    println!("reach {}", serde_json::to_value(&reach).unwrap());
    assert_eq!(reach.kind, crate::domain::credential::ReachKind::Account);
    assert_eq!(reach.login.as_deref(), Some("octo-person"));
}

/// H8: over a plaintext gateway address the token is never sent to be
/// grounded; the grounding answers the channel's code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plaintext_gateway_address_never_carries_a_token_to_be_grounded() {
    let stub = StubGateway::new(vec![], grounding_result(&[("inst-play2-id", "play2")]));
    let (url, _shutdown) = serve_plaintext(stub.clone()).await;
    let h = harness(Setup {
        remote_servers: vec![SERVER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;

    let refusal = h
        .service
        .ground_remote_token(
            &h.tenant,
            USER,
            SERVER,
            "cortex.ground",
            &SensitiveString::new(MARKER),
        )
        .await
        .expect_err("refused");
    assert!(matches!(
        refusal,
        crate::application::credential_service::GroundingRefusal::Unreachable { ref code, .. }
            if code == "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL"
    ));
    assert!(stub.received.lock().unwrap().tools.is_empty());
}

// ---------------------------------------------------------------------------
// The grounding a gateway answers beside the result (ADR-132 H9a)
// ---------------------------------------------------------------------------

/// The `_grounding` object a server answers on `initialize`, as the gateway
/// writes it into `grounding_json`, for a token reaching `instances`.
fn grounding_json(instances: &[(&str, &str)]) -> String {
    json!({
        "instance": {"id": "root-id", "slug": "main"},
        "you": {
            "currentWorkspace": null,
            "instances": instances
                .iter()
                .map(|(id, slug)| json!({"id": id, "slug": slug, "name": slug, "role": "member"}))
                .collect::<Vec<_>>(),
        },
    })
    .to_string()
}

/// Store a token through a TLS gateway served by `stub`: the store's answer
/// and the reach the binding recorded, if one was stored.
async fn store_through(
    stub: &StubGateway,
) -> (
    anyhow::Result<CredentialBindingId>,
    Option<crate::domain::credential::BindingReach>,
) {
    use crate::application::credential_service::CredentialManagementService;
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let tenant = h.tenant.clone();
    let service = Arc::new(h.service);
    grounded_by(&vault, &service);
    let stored = vault.service.store_api_key(store_command(&tenant)).await;
    let reach = match &stored {
        Ok(id) => vault
            .bindings
            .find_by_id(id)
            .await
            .unwrap()
            .and_then(|binding| binding.metadata.reach),
        Err(_) => None,
    };
    (stored, reach)
}

/// H9a: a gateway that answers `grounding_json` beside the `cortex.ground`
/// result grounds the binding from it, and the result is not read: neither
/// a result naming another instance nor one that is not JSON changes the
/// reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grounding_answered_beside_the_result_grounds_the_binding_without_the_result() {
    let cases = [
        (
            "a result naming another instance",
            grounding_result(&[("inst-other-id", "other")]),
        ),
        (
            "a result that is not JSON",
            Answer::Result("not json".to_string()),
        ),
    ];
    let mut failures = Vec::new();
    for (case, answer) in cases {
        let stub = StubGateway::new(vec![], answer)
            .with_grounding(grounding_json(&[("inst-play2-id", "play2")]));
        let (stored, reach) = store_through(&stub).await;
        if let Err(e) = &stored {
            failures.push(format!("{case}: the store refused: {e}"));
            continue;
        }
        let reach = reach.expect("reach recorded");
        println!("{case}: reach {}", serde_json::to_value(&reach).unwrap());
        let left = (reach.instance_slug.as_deref(), reach.instance_id.as_deref());
        let right = (Some("play2"), Some("inst-play2-id"));
        if left != right {
            failures.push(format!(
                "{case}: the reach was not read from grounding_json: left {left:?} right {right:?}"
            ));
        }
        if stub.received.lock().unwrap().tools.len() != 1 {
            failures.push(format!("{case}: the grounding was not one InvokeTool"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// H9a: a gateway that answers `grounding_json` empty (an older gateway, or
/// a server whose `initialize` carried no `_grounding`) leaves the grounding
/// to the result's text, as before the field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_grounding_falls_back_to_the_results_text() {
    let stub = StubGateway::new(vec![], grounding_result(&[("inst-play2-id", "play2")]));
    let (stored, reach) = store_through(&stub).await;
    if let Err(e) = &stored {
        panic!("the store refused a grounding in the result's text: {e}");
    }
    let reach = reach.expect("reach recorded");
    println!("fallback: reach {}", serde_json::to_value(&reach).unwrap());
    assert_eq!(reach.kind, crate::domain::credential::ReachKind::Instance);
    assert_eq!(
        (reach.instance_slug.as_deref(), reach.instance_id.as_deref()),
        (Some("play2"), Some("inst-play2-id")),
        "the reach was not read from the result's text"
    );
}

// ---------------------------------------------------------------------------
// Zaru ADR-0055 D15, D16: the dispatch chooses the binding, and a declared
// context it fills brings the server's tools
// ---------------------------------------------------------------------------

const CHOSEN: &str = "Mk12-chosen-binding-token";

/// The dispatch's `contexts`: `choice` for `SERVER`.
fn choosing(choice: Value) -> Value {
    let mut contexts = serde_json::Map::new();
    contexts.insert(SERVER.to_string(), choice);
    Value::Object(contexts)
}
const NEWEST_GRANTED: &str = "Mk12-newest-granted-token";

/// D15: a call carries the binding the execution's dispatch chose, though
/// it is older and granted to nothing, where the newest binding is granted
/// to all the person's agents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_carries_the_binding_the_dispatch_chose() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(json!(chosen.0.to_string()))),
        ..Setup::gateway(&url)
    })
    .await;

    h.call(h.execution, &format!("{SERVER}.pages.read"))
        .await
        .expect("the call is made");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    assert_eq!(
        received.tools[0].credential.as_ref().unwrap().value,
        CHOSEN,
        "the call did not carry the chosen binding's secret"
    );
}

/// D2, D15: a choice of none refuses the call `CREDENTIAL_BINDING_REQUIRED`
/// under an all-agents grant, and a chosen binding that is not the person's
/// own active one for the server is refused the same; each with its
/// sentence, and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_choice_of_none_or_of_a_binding_not_the_persons_is_refused_and_nothing_is_sent() {
    let tool = format!("{SERVER}.pages.read");
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let others = vault
        .bind(
            &TenantId::for_consumer_user("user-2").unwrap(),
            "user-2",
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let mut complaints = Vec::new();
    for (case, choice, expected) in [
        (
            "none",
            Value::Null,
            format!("This tool needs your own credential for '{SERVER}', and none was chosen for this run."),
        ),
        (
            "a deleted binding",
            json!(crate::domain::credential::CredentialBindingId::new().0.to_string()),
            format!(
                "This tool needs your own credential for '{SERVER}', and the one chosen for this run no longer exists."
            ),
        ),
        (
            "another person's binding",
            json!(others.0.to_string()),
            format!(
                "This tool needs your own credential for '{SERVER}', and the one chosen for this run is not an active credential of yours for it."
            ),
        ),
    ] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let h = harness(Setup {
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            remote_servers: vec![SERVER.to_string()],
            contexts: Some(choosing(choice)),
            ..Setup::gateway(&url)
        })
        .await;
        match h.call(h.execution, &tool).await {
            Ok(value) => complaints.push(format!("{case}: the call was made: {value}")),
            Err(err) => {
                let refusal = err.refusal();
                if refusal.code != "CREDENTIAL_BINDING_REQUIRED" {
                    complaints.push(format!("{case}: refused {}", refusal.code));
                }
                if refusal.message != expected {
                    complaints.push(format!("{case}: the sentence was \"{}\"", refusal.message));
                }
            }
        }
        if !stub.received.lock().unwrap().tools.is_empty() {
            complaints.push(format!("{case}: a call reached the gateway"));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// D16: an agent declaring the server as a context, filled with a binding,
/// lists the server's tools without `tools` naming them, the gateway listing
/// them with the chosen binding; an agent that does not declare it lists
/// none of them; the security context still filters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declared_filled_context_lists_its_servers_tools_and_an_undeclared_one_none() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let contexts = Some(choosing(json!(chosen.0.to_string())));

    let mut complaints = Vec::new();
    for (case, tools, declared, patterns, expected) in [
        (
            "declared",
            vec![],
            vec![(SERVER, false)],
            vec!["*"],
            vec!["notes-1.lookup"],
        ),
        (
            "undeclared",
            vec!["ext.lookup"],
            vec![],
            vec!["*"],
            vec!["ext.lookup"],
        ),
        (
            "declared, filtered out",
            vec!["ext.lookup"],
            vec![(SERVER, true)],
            vec!["ext.*"],
            vec!["ext.lookup"],
        ),
    ] {
        let h = harness(Setup {
            agent_tools: tools,
            agent_contexts: declared,
            context_patterns: patterns,
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            remote_servers: vec![SERVER.to_string()],
            contexts: contexts.clone(),
            ..Setup::gateway(&url)
        })
        .await;
        let listed = h
            .service
            .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
            .await
            .unwrap();
        if names(&listed) != expected {
            complaints.push(format!(
                "{case}: listed {:?}, expected {expected:?}",
                names(&listed)
            ));
        }
        if case == "declared" {
            let received = stub.received.lock().unwrap();
            let listing = received.lists.last();
            let carried = listing
                .and_then(|l| l.bound_servers.first())
                .and_then(|b| b.credential.as_ref())
                .map(|c| c.value.clone());
            if carried.as_deref() != Some(CHOSEN) {
                complaints.push(format!(
                    "{case}: the listing carried {carried:?}, not the chosen binding's secret"
                ));
            }
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// A filled declared context brings its whole server only when the
/// manifest's `spec.tools` names none of that server's tools: an agent
/// naming `nuclear-notes.pages.read` sees exactly that tool of the server,
/// and one naming no tool sees every tool the server lists for the binding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filled_context_brings_only_the_named_tools_when_the_manifest_names_some() {
    const NOTES: &str = "nuclear-notes";
    let stub = StubGateway::new(vec![], remote_result()).with_tools_for(
        CHOSEN,
        &["pages.read", "search.literal", "me.set_current_workspace"],
    );
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = vault
        .bind(
            &tenant,
            USER,
            NOTES,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let contexts = Some(json!({ NOTES: chosen.0.to_string() }));

    let mut complaints = Vec::new();
    for (case, tools, expected) in [
        (
            "names one tool of the server",
            vec!["nuclear-notes.pages.read"],
            vec!["nuclear-notes.pages.read"],
        ),
        (
            "names no tool",
            vec![],
            vec![
                "nuclear-notes.lookup",
                "nuclear-notes.me.set_current_workspace",
                "nuclear-notes.pages.read",
                "nuclear-notes.search.literal",
            ],
        ),
    ] {
        let h = harness(Setup {
            agent_tools: tools,
            agent_contexts: vec![(NOTES, true)],
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            remote_servers: vec![NOTES.to_string()],
            contexts: contexts.clone(),
            ..Setup::gateway(&url)
        })
        .await;
        let listed = h
            .service
            .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
            .await
            .unwrap();
        if names(&listed) != expected {
            complaints.push(format!(
                "{case}: listed {:?}, expected {expected:?}",
                names(&listed)
            ));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-132 S7, S8: a conversation's call to a remote server, out of band
// from any execution
// ---------------------------------------------------------------------------

/// The payload's `_meta` choosing `choice` for `SERVER`.
fn meta_choosing(choice: Value) -> Value {
    json!({ "contexts": choosing(choice) })
}

impl Harness {
    /// A session of `USER` for `execution` and `agent` (an execution-free
    /// one when `execution` has no record), with a context of `patterns`.
    async fn session_for(
        &self,
        agent: AgentId,
        execution: ExecutionId,
        patterns: &[&str],
    ) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = crate::domain::seal_session::SealSession::new(
            agent,
            execution,
            vec![],
            token.clone(),
            security_context(patterns),
            self.tenant.clone(),
        )
        .with_principal_metadata(
            Some(USER.to_string()),
            Some(USER.to_string()),
            None,
            None,
        );
        self.sessions.save(session).await.unwrap();
        token
    }

    /// One `tools/call` through the invoke route with the payload's `_meta`.
    async fn route_with_meta(
        &self,
        token: &str,
        tool: &str,
        meta: Option<Value>,
    ) -> Result<Value, SealSessionError> {
        self.service
            .invoke_tool_with_meta(
                &RouteEnvelope {
                    token: token.to_string().into(),
                    tool: tool.to_string(),
                    args: json!({"query": "q"}),
                    nonce: uuid::Uuid::new_v4().to_string(),
                },
                meta.as_ref(),
            )
            .await
    }

    /// One `tools/list` through the context-tools route, with `nonce`.
    async fn list_with_meta(
        &self,
        token: &str,
        meta: Option<Value>,
        nonce: &str,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        self.listing_with_meta(token, meta, nonce)
            .await
            .map(|listing| listing.tools)
    }

    /// One `tools/list` through the context-tools route, answered whole:
    /// the tools and the chosen own servers that could not be listed.
    async fn listing_with_meta(
        &self,
        token: &str,
        meta: Option<Value>,
        nonce: &str,
    ) -> Result<super::ContextToolListing, SealSessionError> {
        self.service
            .list_context_tools(
                &RouteEnvelope {
                    token: token.to_string().into(),
                    tool: "tools/list".to_string(),
                    args: json!({}),
                    nonce: nonce.to_string(),
                },
                meta.as_ref(),
            )
            .await
    }
}

/// S7: a conversation's call (a session with no execution) carries the
/// binding its payload's `_meta.contexts` chose, though it is granted to
/// nothing and a newer binding is granted to all the person's agents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversations_call_carries_the_binding_its_meta_chose_with_no_grant() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    h.route_with_meta(
        &token,
        &format!("{SERVER}.pages.read"),
        Some(meta_choosing(json!(chosen.0.to_string()))),
    )
    .await
    .expect("the call is made");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    assert_eq!(
        received.tools[0].credential.as_ref().unwrap().value,
        CHOSEN,
        "the conversation's call did not carry the binding its _meta chose"
    );
}

/// S7 with D15's rules: a conversation that chose none is refused under an
/// all-agents grant; a binding that is not the person's own active one for
/// the server (another person's, or the person's own revoked one) is
/// refused; each with its sentence, and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversations_choice_of_none_or_of_a_binding_not_the_persons_own_active_one_is_refused()
{
    let tool = format!("{SERVER}.pages.read");
    let none_sentence = format!(
        "This tool needs your own credential for '{SERVER}', and none was chosen for this run."
    );
    let not_yours_sentence = format!(
        "This tool needs your own credential for '{SERVER}', and the one chosen for this run is not an active credential of yours for it."
    );
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let others = vault
        .bind(
            &TenantId::for_consumer_user("user-2").unwrap(),
            "user-2",
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let revoked = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let mut binding = vault.bindings.find_by_id(&revoked).await.unwrap().unwrap();
    binding.status = CredentialStatus::Revoked;
    vault.bindings.save(&binding).await.unwrap();

    let mut complaints = Vec::new();
    for (case, choice, expected) in [
        ("none", Value::Null, none_sentence),
        (
            "another person's binding",
            json!(others.0.to_string()),
            not_yours_sentence.clone(),
        ),
        (
            "the person's own revoked binding",
            json!(revoked.0.to_string()),
            not_yours_sentence,
        ),
    ] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
        let token = h
            .session_for(AgentId::new(), ExecutionId::new(), &["*"])
            .await;
        match h
            .route_with_meta(&token, &tool, Some(meta_choosing(choice)))
            .await
        {
            Ok(value) => complaints.push(format!("{case}: the call was made: {value}")),
            Err(err) => {
                let refusal = err.refusal();
                if refusal.code != "CREDENTIAL_BINDING_REQUIRED" {
                    complaints.push(format!("{case}: refused {}", refusal.code));
                }
                if refusal.message != expected {
                    complaints.push(format!("{case}: the sentence was \"{}\"", refusal.message));
                }
            }
        }
        if !stub.received.lock().unwrap().tools.is_empty() {
            complaints.push(format!("{case}: a call reached the gateway"));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// D15, D17 beside S7: a session whose execution has a record takes the
/// execution's choice and ignores the call's `_meta.contexts`, though the
/// `_meta` names another binding of the same person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inside_an_execution_the_records_choice_governs_and_meta_is_ignored() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let dispatched = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let in_meta = vault
        .bind(
            &tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[],
        )
        .await;
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(json!(dispatched.0.to_string()))),
        ..Setup::gateway(&url)
    })
    .await;
    let token = h.session_for(h.agent_id, h.execution, &["*"]).await;

    h.route_with_meta(
        &token,
        &format!("{SERVER}.pages.read"),
        Some(meta_choosing(json!(in_meta.0.to_string()))),
    )
    .await
    .expect("the call is made");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    assert_eq!(
        received.tools[0].credential.as_ref().unwrap().value,
        CHOSEN,
        "inside an execution the call's _meta chose the credential, not the record"
    );
}

/// Zaru ADR-0085 S5, S6: in a team-workspace conversation (a SEAL session
/// acting in the team's tenant), the binding of a server the platform
/// registers (GitHub, Carbon Forge) that the person added in that team for
/// themselves alone is listed with its credential and called with it, in the
/// team's tenant. Another member's in the same team, and the person's own of
/// their own workspace, each chosen by its id, are neither listed nor sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_conversation_lists_and_calls_only_what_the_person_added_in_the_team() {
    const THEIRS: &str = "Mk-another-members-token";
    const ELSEWHERE: &str = "Mk-own-workspaces-token";
    let team_tenant = crate::domain::team::TeamSlug::new(crate::domain::team::TeamId::new())
        .to_tenant_id()
        .unwrap();
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        tenant: Some(team_tenant.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    let own = vault
        .bind(
            &team_tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let theirs = vault
        .bind(
            &team_tenant,
            "user-2",
            SERVER,
            CredentialType::Secret,
            &[("value", THEIRS)],
            &[],
        )
        .await;
    let elsewhere = vault
        .bind(
            &TenantId::for_consumer_user(USER).unwrap(),
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", ELSEWHERE)],
            &[],
        )
        .await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let meta = |id: CredentialBindingId| Some(meta_choosing(json!(id.0.to_string())));

    let listed = h
        .list_with_meta(&token, meta(own), "team-registered")
        .await
        .expect("the team conversation lists");
    assert_eq!(
        names(&listed),
        vec![format!("{SERVER}.lookup")],
        "the person's own binding was not listed in the team conversation"
    );
    h.route_with_meta(&token, &format!("{SERVER}.pages.read"), meta(own))
        .await
        .expect("the person's own binding is called in the team conversation");
    {
        let received = stub.received.lock().unwrap();
        assert_eq!(received.tools.len(), 1, "the call was dialled once");
        assert_eq!(received.tools[0].credential.as_ref().unwrap().value, CHOSEN);
        assert_eq!(received.tools[0].tenant_id, team_tenant.as_str());
    }

    for (whose, id, request) in [
        ("another member's", theirs, "team-theirs"),
        ("the person's own workspace's", elsewhere, "team-elsewhere"),
    ] {
        let answered = h
            .listing_with_meta(&token, meta(id), request)
            .await
            .expect("the team conversation lists");
        assert!(
            names(&answered.tools).is_empty(),
            "{whose} binding was listed: {:?}",
            names(&answered.tools)
        );
        // Zaru ADR-0085 S3: told, never only left out.
        let told: Vec<(&str, &str)> = answered
            .unlisted
            .iter()
            .map(|u| (u.binding_id.as_str(), u.code.as_str()))
            .collect();
        assert_eq!(
            told,
            vec![(id.0.to_string().as_str(), "CONNECTION_NOT_USABLE_HERE")],
            "{whose} binding was left out without a line"
        );
        let _ = h
            .route_with_meta(&token, &format!("{SERVER}.pages.read"), meta(id))
            .await;
    }
    let received = stub.received.lock().unwrap();
    let sent: Vec<&str> = received
        .tools
        .iter()
        .filter_map(|call| call.credential.as_ref().map(|c| c.value.as_str()))
        .chain(
            received
                .lists
                .iter()
                .flat_map(|list| list.bound_servers.iter())
                .filter_map(|b| b.credential.as_ref().map(|c| c.value.as_str())),
        )
        .collect();
    assert!(
        !sent.contains(&THEIRS) && !sent.contains(&ELSEWHERE),
        "a credential of another member or another workspace was sent: {sent:?}"
    );
}

/// A harness in a team's workspace whose gateway knows `SERVER`, with
/// `vault`'s team as the team of the workspace.
async fn team_harness(url: &str, tls: &Tls, vault: &Vault) -> Harness {
    harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        tenant: Some(
            crate::domain::team::TeamSlug::new(crate::domain::team::TeamId::new())
                .to_tenant_id()
                .unwrap(),
        ),
        team: vault.team.clone(),
        ..Setup::gateway(url)
    })
    .await
}

/// A run already going in a team's workspace carries its person's connection
/// while they are a member of the team; its next call after that is refused,
/// and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_a_team_carries_a_connection_only_while_its_person_is_a_member() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = team_harness(&url, &tls, &vault).await;
    let own = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;
    h.choose(SERVER, own);
    let tool = format!("{SERVER}.pages.read");
    h.call(h.execution, &tool)
        .await
        .expect("a member's run calls with their connection");

    vault.team.apply(Change::PersonNotAMember, USER);
    let refused = h.call(h.execution, &tool).await;

    assert_eq!(
        stub.received.lock().unwrap().tools.len(),
        1,
        "the call after the membership ended reached the gateway"
    );
    let refusal = refused.expect_err("the call is refused").refusal();
    assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");
}

/// The token a run holds for its own Carbon Forge calls was given for its
/// person, and ends with their membership as their connection does. A run a
/// workload started has no person, and keeps its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_own_token_is_carried_in_a_team_only_while_its_person_is_a_member() {
    use crate::application::credential_service::ToolCredentialSource;
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let mut h = team_harness(&url, &tls, &vault).await;
    h.service = h.service.with_run_tree_server(SERVER);
    let workload =
        crate::domain::workload_identity_exchange::machine_subject(&h.tenant, uuid::Uuid::new_v4());
    let run = uuid::Uuid::new_v4();
    for sub in [USER, workload.as_str()] {
        vault
            .service
            .store_execution_token(
                &h.tenant,
                sub,
                run,
                &crate::domain::execution_token::ExecutionToken {
                    token_id: "token-id".to_string(),
                    secret: SensitiveString::new(MARKER),
                    user_id: "their-user".to_string(),
                },
            )
            .await
            .unwrap();
    }
    let call = |sub: String| {
        let acting = ToolInvocationService::run_acting(Some(&sub), None, Default::default());
        let (service, tenant) = (&h.service, &h.tenant);
        async move {
            service
                .invoke_remote_tool_for_run(run, tenant, &acting, SERVER, "lanes.get", json!({}))
                .await
        }
    };
    call(USER.to_string())
        .await
        .expect("a member's run calls with its token");

    vault.team.apply(Change::PersonNotAMember, USER);
    let refused = call(USER.to_string()).await;
    assert_eq!(
        stub.received.lock().unwrap().tools.len(),
        1,
        "the call after the membership ended reached the gateway"
    );
    let refusal = refused.expect_err("the call is refused").refusal();
    assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");

    call(workload)
        .await
        .expect("a workload's run calls with its token");
}

/// AEGIS ADR-147 X4: the end of a run gives back the token it held, also
/// when its person is no longer in the team. That one call is made with
/// their connection, and no other is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_run_gives_back_its_token_whoever_is_in_the_team() {
    use crate::application::credential_service::ToolCredentialSource;
    use crate::domain::execution_token::{ExecutionToken, ExecutionTokens};
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let mut h = team_harness(&url, &tls, &vault).await;
    h.service = h.service.with_run_tree_server(SERVER);
    let own = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;
    let contexts = crate::domain::execution::ExecutionContexts::from_value(Some(&json!({
        SERVER: own.0.to_string()
    })));
    let run = uuid::Uuid::new_v4();
    vault
        .service
        .store_execution_token(
            &h.tenant,
            USER,
            run,
            &ExecutionToken {
                token_id: "token-id".to_string(),
                secret: SensitiveString::new("the-runs-token"),
                user_id: "their-user".to_string(),
            },
        )
        .await
        .unwrap();

    vault.team.apply(Change::PersonNotAMember, USER);
    let acting = ToolInvocationService::run_acting(Some(USER), None, contexts.clone());
    let other = h
        .service
        .invoke_remote_tool_with_binding_for_run(
            run,
            &h.tenant,
            &acting,
            SERVER,
            "tokens.revoke_execution",
            json!({ "token_id": "token-id" }),
        )
        .await;
    assert!(
        other.is_err(),
        "a call that is not the run's end carried the connection"
    );
    h.service
        .release_for_run(&h.tenant, Some(USER), run, &contexts)
        .await;

    {
        let received = stub.received.lock().unwrap();
        let calls: Vec<&str> = received.tools.iter().map(|c| c.tool.as_str()).collect();
        assert_eq!(calls, vec!["tokens.revoke_execution"]);
        let call = &received.tools[0];
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments_json).unwrap(),
            json!({ "token_id": "token-id" })
        );
        assert_eq!(call.credential.as_ref().unwrap().value, MARKER);
    }
    assert!(
        vault
            .service
            .execution_token(&h.tenant, USER, run)
            .await
            .unwrap()
            .is_none(),
        "the token's secret was kept"
    );
}

/// A store of teams that does not answer says nothing about the person: the
/// call fails as a fault of this node, not as a connection that is missing,
/// and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_that_cannot_be_read_is_not_told_as_a_missing_connection() {
    for change in [Change::TeamUnread, Change::MembershipUnread] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let mut h = team_harness(&url, &tls, &vault).await;
        h.service = h.service.with_run_tree_server(SERVER);
        let own = vault
            .bind(
                &h.tenant,
                USER,
                SERVER,
                CredentialType::Secret,
                &[("value", MARKER)],
                &[],
            )
            .await;
        let acting = ToolInvocationService::run_acting(
            Some(USER),
            None,
            crate::domain::execution::ExecutionContexts::from_value(Some(&json!({
                SERVER: own.0.to_string()
            }))),
        );
        let run = uuid::Uuid::new_v4();
        vault.team.apply(change, USER);

        let with_connection = h
            .service
            .invoke_remote_tool_with_binding_for_run(
                run,
                &h.tenant,
                &acting,
                SERVER,
                "pages.read",
                json!({}),
            )
            .await;
        let with_token = h
            .service
            .invoke_remote_tool_for_run(run, &h.tenant, &acting, SERVER, "blobs.get", json!({}))
            .await;

        for (case, answer) in [("connection", with_connection), ("token", with_token)] {
            let refusal = answer.expect_err(case).refusal();
            assert_eq!(
                (refusal.http_status, refusal.code),
                (503, "SERVICE_UNAVAILABLE"),
                "{change:?}, {case}"
            );
        }
        assert!(
            stub.received.lock().unwrap().tools.is_empty(),
            "{change:?}: a call reached the gateway"
        );
    }
}

/// A run with several connections of one server is told their names only
/// while its person is in the team.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_names_connections_only_while_the_person_is_in_the_team() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = team_harness(&url, &tls, &vault).await;
    let mut chosen = Vec::new();
    for label in ["first label", "second label"] {
        let id = vault
            .bind_labelled(&h.tenant, SERVER, MARKER, label, None)
            .await;
        chosen.push(id.0.to_string());
    }
    let acting = ToolInvocationService::run_acting(
        Some(USER),
        None,
        crate::domain::execution::ExecutionContexts::from_value(Some(&json!({ SERVER: chosen }))),
    );
    let run = uuid::Uuid::new_v4();
    let mut told = Vec::new();
    for ended in [false, true] {
        if ended {
            vault.team.apply(Change::PersonNotAMember, USER);
        }
        let refusal = h
            .service
            .invoke_remote_tool_with_binding_for_run(
                run,
                &h.tenant,
                &acting,
                SERVER,
                "pages.read",
                json!({}),
            )
            .await
            .expect_err("no connection was named")
            .refusal();
        assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");
        told.push(refusal.message);
    }
    for label in ["first label", "second label"] {
        assert!(
            told[0].contains(label),
            "a member was not told: {}",
            told[0]
        );
        assert!(!told[1].contains(label), "told after: {}", told[1]);
    }
    assert!(stub.received.lock().unwrap().tools.is_empty());
}

/// S7: `_meta` never reaches the remote server: the call's arguments go to
/// the gateway exactly as the model wrote them, with no `_meta` and no
/// `contexts` added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meta_never_reaches_the_remote_servers_arguments() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    h.route_with_meta(
        &token,
        &format!("{SERVER}.pages.read"),
        Some(meta_choosing(json!(chosen.0.to_string()))),
    )
    .await
    .expect("the call is made");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1);
    let sent: Value = serde_json::from_str(&received.tools[0].arguments_json).unwrap();
    assert_eq!(
        sent,
        json!({"query": "q"}),
        "the remote server's arguments carried more than the call's own"
    );
}

/// S7: a malformed `_meta.contexts` is refused before anything runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_meta_contexts_is_refused_before_anything_runs() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    let err = h
        .route_with_meta(
            &token,
            &format!("{SERVER}.pages.read"),
            Some(json!({"contexts": {SERVER: "not-a-uuid"}})),
        )
        .await
        .expect_err("a malformed choice is refused");
    let refusal = err.refusal();
    assert_eq!(
        (refusal.code, refusal.message.as_str()),
        (
            "INVALID_ARGUMENTS",
            "Invalid tool arguments: 'contexts' must be an object naming, for each server, a binding id, a list of binding ids, or null"
        )
    );
    assert!(stub.received.lock().unwrap().tools.is_empty());
}

/// S8: the context-tools listing lists, with the chosen binding's
/// credential, only the servers the conversation chose a binding for (a
/// server bound under an all-agents grant but not named is not listed), only
/// their tools the session's context permits, and nothing with no choice;
/// a session whose execution has a record is refused 403.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_context_tools_listing_lists_only_the_chosen_binding_filtered_and_refuses_an_agents_run(
) {
    const OTHER: &str = "notes-2";
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string(), OTHER.to_string()],
        ..Setup::gateway(&url)
    })
    .await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    vault
        .bind(
            &h.tenant,
            USER,
            OTHER,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    let meta = || Some(meta_choosing(json!(chosen.0.to_string())));
    let mut complaints = Vec::new();

    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    match h.list_with_meta(&token, meta(), "n-1").await {
        Ok(tools) => {
            if names(&tools) != vec![format!("{SERVER}.lookup")] {
                complaints.push(format!("the chosen listing was {:?}", names(&tools)));
            }
        }
        Err(e) => complaints.push(format!("the chosen listing was refused: {e:?}")),
    }
    {
        let received = stub.received.lock().unwrap();
        let bound: Vec<(String, String)> = received
            .lists
            .iter()
            .flat_map(|list| list.bound_servers.iter())
            .map(|b| {
                (
                    b.server.clone(),
                    b.credential.as_ref().unwrap().value.clone(),
                )
            })
            .collect();
        if bound != vec![(SERVER.to_string(), CHOSEN.to_string())] {
            complaints.push(format!("the gateway was asked to list {bound:?}"));
        }
    }

    let narrow = h
        .session_for(AgentId::new(), ExecutionId::new(), &["ext.*"])
        .await;
    match h.list_with_meta(&narrow, meta(), "n-2").await {
        Ok(tools) if tools.is_empty() => {}
        other => complaints.push(format!(
            "a context not permitting the server listed {:?}",
            other.map(|t| names(&t))
        )),
    }

    match h.list_with_meta(&token, None, "n-3").await {
        Ok(tools) if tools.is_empty() => {}
        other => complaints.push(format!("no choice listed {:?}", other.map(|t| names(&t)))),
    }

    let run = h.session_for(h.agent_id, h.execution, &["*"]).await;
    match h.list_with_meta(&run, meta(), "n-4").await {
        Ok(tools) => complaints.push(format!("an agent's run was listed {:?}", names(&tools))),
        Err(e) => {
            let refusal = e.refusal();
            if (refusal.http_status, refusal.code, refusal.message.as_str())
                != (
                    403,
                    "EXECUTION_BOUND_SESSION",
                    "This listing is for a conversation, not an agent's run.",
                )
            {
                complaints.push(format!("an agent's run was refused {refusal:?}"));
            }
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// S8: a replayed listing within the freshness window is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_context_tools_listing_is_refused() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        replay_protection: true,
        ..Setup::gateway(&url)
    })
    .await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let meta = || Some(meta_choosing(json!(chosen.0.to_string())));

    h.list_with_meta(&token, meta(), "same-signature")
        .await
        .expect("the first listing is answered");
    let err = h
        .list_with_meta(&token, meta(), "same-signature")
        .await
        .expect_err("a replayed listing is refused");
    assert!(
        matches!(err, SealSessionError::ReplayProtectionFailed(_)),
        "the replayed listing was answered {err:?}"
    );
}

// ---------------------------------------------------------------------------
// AEGIS ADR-132 Update (13) S11 to S11l: several bindings of one server, and
// ADR-125's Update of 2026-10-07 (2): several mailboxes
// ---------------------------------------------------------------------------

const WORK: &str = "Mk13-work-binding-token";
const BLANK: &str = "Mk13-blank-label-binding-token";
const ARCHIVE: &str = "Mk13-archive-binding-token";

/// The first eight hex digits of `id`, as S11c names a binding by.
fn hex8(id: CredentialBindingId) -> String {
    id.0.simple().to_string()[..8].to_string()
}

impl Vault {
    /// Store an active binding of `USER` to `server` holding `value`,
    /// granted to nothing, with `label` and `reach`.
    async fn bind_labelled(
        &self,
        tenant: &TenantId,
        server: &str,
        value: &str,
        label: &str,
        reach: Option<crate::domain::credential::BindingReach>,
    ) -> CredentialBindingId {
        let id = self
            .bind(
                tenant,
                USER,
                server,
                CredentialType::Secret,
                &[("value", value)],
                &[],
            )
            .await;
        let mut binding = self.bindings.find_by_id(&id).await.unwrap().unwrap();
        binding.metadata.label = label.to_string();
        binding.metadata.reach = reach;
        self.bindings.save(&binding).await.unwrap();
        id
    }
}

/// A reach of one instance, `slug`.
fn instance_reach(slug: &str) -> Option<crate::domain::credential::BindingReach> {
    Some(crate::domain::credential::BindingReach {
        kind: crate::domain::credential::ReachKind::Instance,
        instance_slug: Some(slug.to_string()),
        instance_id: Some(format!("inst-{slug}")),
        workspace_id: None,
        login: None,
        grounded_at: chrono::Utc::now(),
        host: None,
        tool_count: None,
    })
}

/// Three bindings of `USER` to `SERVER`: "Work notes" reaching `work`
/// (chosen), "work notes " with no reach (not chosen, so the first is named
/// with its digits), and an empty label reaching every instance (chosen).
/// The gateway lists `notes-1.write` for the first only.
struct ThreeBindings {
    work: CredentialBindingId,
    archive: CredentialBindingId,
    blank: CredentialBindingId,
}

impl ThreeBindings {
    async fn bind(vault: &Vault) -> Self {
        let tenant = TenantId::for_consumer_user(USER).unwrap();
        let work = vault
            .bind_labelled(
                &tenant,
                SERVER,
                WORK,
                "  Work notes ",
                instance_reach("work"),
            )
            .await;
        let archive = vault
            .bind_labelled(&tenant, SERVER, ARCHIVE, "work notes", None)
            .await;
        let blank = vault
            .bind_labelled(
                &tenant,
                SERVER,
                BLANK,
                "",
                Some(crate::domain::credential::BindingReach {
                    kind: crate::domain::credential::ReachKind::Apex,
                    instance_slug: None,
                    instance_id: None,
                    workspace_id: None,
                    login: None,
                    grounded_at: chrono::Utc::now(),
                    host: None,
                    tool_count: None,
                }),
            )
            .await;
        Self {
            work,
            archive,
            blank,
        }
    }

    fn work_name(&self) -> String {
        format!("Work notes ({})", hex8(self.work))
    }

    fn blank_name(&self) -> String {
        hex8(self.blank)
    }

    /// The set chosen: the blank one first, then "Work notes".
    fn chosen(&self) -> Value {
        json!([self.blank.0.to_string(), self.work.0.to_string()])
    }
}

/// The `_context` property of `tool` in `tools`, and whether it is required.
fn context_property(
    tools: &[crate::infrastructure::tool_router::ToolMetadata],
    tool: &str,
) -> Option<(Value, bool)> {
    let tool = tools.iter().find(|t| t.name == tool)?;
    let property = tool.input_schema["properties"]["_context"].clone();
    let required = tool.input_schema["required"]
        .as_array()
        .is_some_and(|r| r.iter().any(|v| v == "_context"));
    (!property.is_null()).then_some((property, required))
}

/// S11c, S11d, S11k: a run whose dispatch chose two bindings of one server
/// lists each of the server's tools once; each takes a required `_context`
/// whose `enum` names, in the set's order, the bindings whose own listing
/// carried the tool, with what each reaches; each binding is listed by its
/// own request carrying exactly one bound server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_bindings_of_one_server_list_each_tool_once_with_context_naming_them() {
    let stub = StubGateway::new(vec![], remote_result()).with_tools_for(WORK, &["write"]);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let three = ThreeBindings::bind(&vault).await;
    let h = harness(Setup {
        agent_contexts: vec![(SERVER, true)],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(three.chosen())),
        ..Setup::gateway(&url)
    })
    .await;

    let listed = h
        .service
        .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .unwrap();
    let mut complaints = Vec::new();
    if names(&listed) != vec!["notes-1.lookup", "notes-1.write"] {
        complaints.push(format!("listed {:?}", names(&listed)));
    }
    let both = format!(
        "Which of your {SERVER} contexts this call uses: {} (every instance); {} (work)",
        three.blank_name(),
        three.work_name()
    );
    let only_work = format!(
        "Which of your {SERVER} contexts this call uses: {} (work)",
        three.work_name()
    );
    for (tool, expected_enum, expected_description) in [
        (
            "notes-1.lookup",
            json!([three.blank_name(), three.work_name()]),
            both,
        ),
        ("notes-1.write", json!([three.work_name()]), only_work),
    ] {
        match context_property(&listed, tool) {
            None => complaints.push(format!("{tool} takes no _context")),
            Some((property, required)) => {
                if property["enum"] != expected_enum {
                    complaints.push(format!("{tool}: _context enum {}", property["enum"]));
                }
                if property["description"] != json!(expected_description) {
                    complaints.push(format!(
                        "{tool}: _context description {}",
                        property["description"]
                    ));
                }
                if property["type"] != json!("string") {
                    complaints.push(format!("{tool}: _context type {}", property["type"]));
                }
                if !required {
                    complaints.push(format!("{tool}: _context is not required"));
                }
            }
        }
    }
    let received = stub.received.lock().unwrap();
    let per_binding: Vec<Vec<String>> = received
        .lists
        .iter()
        .filter(|l| !l.bound_servers.is_empty())
        .map(|l| {
            l.bound_servers
                .iter()
                .map(|b| b.credential.as_ref().unwrap().value.clone())
                .collect()
        })
        .collect();
    if per_binding != vec![vec![BLANK.to_string()], vec![WORK.to_string()]] {
        complaints.push(format!(
            "the listings carried {per_binding:?}, not one per chosen binding in order"
        ));
    }
    if per_binding.iter().flatten().any(|v| v == ARCHIVE) {
        complaints.push("a binding the dispatch did not choose was listed".to_string());
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    let _ = three.archive;
}

/// S11d, S11k: a set of one binding lists the gateway's schema unchanged,
/// with no `_context`, in the shared listing request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_of_one_binding_lists_the_gateways_schema_unchanged() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let three = ThreeBindings::bind(&vault).await;
    let h = harness(Setup {
        agent_contexts: vec![(SERVER, true)],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(json!([three.work.0.to_string()]))),
        ..Setup::gateway(&url)
    })
    .await;
    let listed = h
        .service
        .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .unwrap();
    assert_eq!(names(&listed), vec!["notes-1.lookup"]);
    assert_eq!(
        listed[0].input_schema,
        json!({"type": "object"}),
        "a one-binding set changed the gateway's schema"
    );
    let received = stub.received.lock().unwrap();
    assert_eq!(received.lists.len(), 1, "one shared listing request");
    assert_eq!(
        received.lists[0].bound_servers[0]
            .credential
            .as_ref()
            .unwrap()
            .value,
        WORK
    );
}

impl Harness {
    /// One internal call of `tool` with `args`.
    async fn call_with(
        &self,
        execution: ExecutionId,
        tool: &str,
        args: Value,
    ) -> Result<Value, SealSessionError> {
        match self
            .service
            .invoke_tool_internal(
                &self.agent_id,
                execution,
                self.tenant.clone(),
                0,
                Vec::new(),
                tool.to_string(),
                args,
            )
            .await?
        {
            ToolInvocationResult::Direct(value) => Ok(value),
            ToolInvocationResult::DispatchRequired(action) => {
                panic!("unexpected dispatch: {action:?}")
            }
        }
    }
}

/// What an agent of a run narrowed by a `network` is refused (AEGIS ADR-169,
/// Update of 2026-12-23): each starts something, fetches, or changes what a
/// later run does.
const REFUSED_IN_A_NARROWED_RUN: [&str; 49] = [
    "web.fetch",
    "web.search",
    "aegis.agent.archive",
    "aegis.agent.create",
    "aegis.agent.demote",
    "aegis.agent.generate",
    "aegis.agent.promote",
    "aegis.agent.unarchive",
    "aegis.agent.update",
    "aegis.document.render",
    "aegis.edge.daemon.release",
    "aegis.edge.fleet.cancel",
    "aegis.edge.fleet.invoke",
    "aegis.edge.spoke.bootstrap",
    "aegis.execute.intent",
    "aegis.goal.cancel",
    "aegis.goal.create",
    "aegis.goal.evaluate",
    "aegis.host_state.apply",
    "aegis.host_state.plan",
    "aegis.provider_state.apply",
    "aegis.provider_state.plan",
    "aegis.schedule.create",
    "aegis.schedule.delete",
    "aegis.schedule.pause",
    "aegis.schedule.resume",
    "aegis.schedule.run_now",
    "aegis.schedule.update",
    "aegis.script.delete",
    "aegis.script.save",
    "aegis.script.update",
    "aegis.task.archive",
    "aegis.task.cancel",
    "aegis.task.execute",
    "aegis.task.unarchive",
    "aegis.workflow.archive",
    "aegis.workflow.cancel",
    "aegis.workflow.create",
    "aegis.workflow.demote",
    "aegis.workflow.executions.archive",
    "aegis.workflow.executions.unarchive",
    "aegis.workflow.generate",
    "aegis.workflow.promote",
    "aegis.workflow.run",
    "aegis.workflow.signal",
    "aegis.workflow.unarchive",
    "aegis.workflow.update",
    "aegis.identity.binding.put",
    "aegis.identity.issuer.put",
];

/// Of `tools`, those whose refusal to the run's agent
/// does not say the run is narrowed, `run_network` being what its input holds.
async fn not_refused_as_narrowed(
    tools: &[&'static str],
    run_network: Option<Value>,
) -> Vec<String> {
    let mut others = Vec::new();
    for &tool in tools {
        let h = harness(Setup {
            workflow_id: Some(uuid::Uuid::new_v4()),
            run_network: run_network.clone(),
            agent_tools: vec![tool],
            ..Setup::gateway("http://127.0.0.1:1")
        })
        .await;
        // The text the agent's model is given, not only the caller's answer.
        let answer = match h.call_with(h.execution, tool, json!({})).await {
            Ok(value) => value.to_string(),
            Err(refusal) => refusal.to_string(),
        };
        if !answer.contains("narrowed") {
            others.push(format!("{tool}: {answer}"));
        }
    }
    others
}

/// An agent's run changes no identity and answers no step that waits for a
/// person, narrowed or not: those refusals come first and have their own
/// sentences.
fn but_identity(others: Vec<String>) -> Vec<String> {
    others
        .into_iter()
        .filter(|answer| {
            !(answer.starts_with("aegis.identity.") && answer.contains("a person's own call")
                || answer.starts_with("aegis.workflow.signal:")
                    && answer.contains("a person must answer"))
        })
        .collect()
}

/// An agent of a narrowed run is refused every tool that would go past the
/// run's network, in a sentence that says the run is narrowed.
#[tokio::test]
async fn an_agent_of_a_narrowed_run_is_refused_what_would_go_past_its_network() {
    let let_through = but_identity(
        not_refused_as_narrowed(&REFUSED_IN_A_NARROWED_RUN, Some(json!({ "egress": [] }))).await,
    );
    assert!(let_through.is_empty(), "not refused: {let_through:#?}");
}

/// A `network` that cannot be read still narrows the run.
#[tokio::test]
async fn a_run_whose_network_cannot_be_read_is_held_as_a_narrowed_one() {
    let let_through = but_identity(
        not_refused_as_narrowed(&REFUSED_IN_A_NARROWED_RUN, Some(json!("open"))).await,
    );
    assert!(let_through.is_empty(), "not refused: {let_through:#?}");
}

/// An agent of a run nobody narrowed still gets each tool's own answer.
#[tokio::test]
async fn an_agent_of_a_run_that_is_not_narrowed_is_not_refused_as_one() {
    let tools = ["web.fetch", "web.search"];
    let own_answers = not_refused_as_narrowed(&tools, None).await;
    assert_eq!(own_answers.len(), tools.len(), "{own_answers:?}");
}

/// A harness child of a narrowed run has no execution of its own: its record
/// names the run it is held with.
#[tokio::test]
async fn a_harness_child_of_a_narrowed_run_is_refused_as_the_runs_agents_are() {
    use crate::domain::harness::{
        HarnessExecution, HarnessExecutionId, HarnessParent, HarnessProfiles, HarnessRepository,
        HarnessState, HarnessUsage,
    };
    use crate::infrastructure::repositories::postgres_harness::InMemoryHarnessRepository;

    for (run_network, refused) in [(Some(json!({})), true), (None, false)] {
        let h = harness(Setup {
            workflow_id: Some(uuid::Uuid::new_v4()),
            run_network,
            ..Setup::gateway("http://127.0.0.1:1")
        })
        .await;
        let run = h.executions.0.lock().unwrap()[&h.execution]
            .input
            .workflow_execution_id
            .expect("the run");
        let child = HarnessExecution {
            id: HarnessExecutionId::new(),
            tenant_id: h.tenant.clone(),
            parent: HarnessParent::WorkflowExecution {
                id: run,
                state: "START".to_string(),
            },
            root_person: Some(USER.to_string()),
            root_run: Some(run),
            security_context_name: CONTEXT.to_string(),
            profile: HarnessProfiles::built_in().get("codex").unwrap().clone(),
            image: "node".to_string(),
            task: "print 1".to_string(),
            working_volume_id: crate::domain::shared_kernel::VolumeId::new(),
            node_id: "node-1".to_string(),
            endpoint: None,
            state: HarnessState::Running,
            exit_code: None,
            error: None,
            usage: HarnessUsage::default(),
            started_at: chrono::Utc::now(),
            ended_at: None,
        };
        let children = Arc::new(InMemoryHarnessRepository::default());
        children.insert(&child).await.unwrap();
        let service = h.service.with_harness_children(children);
        let refusal = service
            .narrowed_run_refusal(&h.tenant, ExecutionId(child.id.0), "web.fetch")
            .await;
        assert_eq!(
            refusal.is_some_and(|sentence| sentence.contains("narrowed")),
            refused
        );
    }
}

/// S11e: a call whose `_context` names one of two chosen bindings carries
/// that binding's credential; `_context` is in the narrative's requested
/// line and never reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_calls_context_picks_the_binding_and_is_removed_before_the_gateway() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let three = ThreeBindings::bind(&vault).await;
    let h = harness(Setup {
        agent_tools: vec!["notes-1.pages.read"],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(three.chosen())),
        ..Setup::gateway(&url)
    })
    .await;
    let mut events = h.service.event_bus.subscribe();

    let mut complaints = Vec::new();
    for (name, credential) in [(three.work_name(), WORK), (three.blank_name(), BLANK)] {
        let args = json!({"query": "q", "_context": name});
        if let Err(e) = h
            .call_with(h.execution, &format!("{SERVER}.pages.read"), args.clone())
            .await
        {
            complaints.push(format!("{name}: refused {e:?}"));
            continue;
        }
        let received = stub.received.lock().unwrap();
        let call = received.tools.last().unwrap();
        if call.credential.as_ref().unwrap().value != credential {
            complaints.push(format!("{name}: the call carried another binding's secret"));
        }
        let sent: Value = serde_json::from_str(&call.arguments_json).unwrap();
        if sent != json!({"query": "q"}) {
            complaints.push(format!("{name}: the gateway received {sent}"));
        }
        let mut requested = None;
        while let Ok(event) = events.try_recv() {
            if let DomainEvent::MCP(crate::domain::events::MCPToolEvent::InvocationRequested {
                arguments,
                ..
            }) = event
            {
                requested = Some(arguments);
            }
        }
        if requested != Some(args) {
            complaints.push(format!(
                "{name}: the narrative's requested line read {requested:?}"
            ));
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// S11e: with two chosen bindings, a call with no `_context`, and one whose
/// `_context` names no chosen binding (shown without control characters, cut
/// at 64), are refused with the binding-required code and their sentences,
/// and nothing reaches the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_without_a_context_or_naming_another_is_refused_before_the_gateway() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let three = ThreeBindings::bind(&vault).await;
    let h = harness(Setup {
        agent_tools: vec!["notes-1.pages.read"],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        contexts: Some(choosing(three.chosen())),
        ..Setup::gateway(&url)
    })
    .await;
    let names = format!("{}, {}", three.blank_name(), three.work_name());
    let long = format!("work\u{7}{}", "x".repeat(80));
    let shown: String = long.chars().filter(|c| !c.is_control()).take(64).collect();
    let mut complaints = Vec::new();
    for (case, args, expected) in [
        (
            "no _context",
            json!({"query": "q"}),
            format!(
                "This tool reaches several of your '{SERVER}' contexts; say which in '_context': {names}."
            ),
        ),
        (
            "an unchosen binding's name",
            json!({"query": "q", "_context": "work notes"}),
            format!(
                "'work notes' is not one of the '{SERVER}' contexts chosen for this run; choose one of: {names}."
            ),
        ),
        (
            "a long value with a control character",
            json!({"query": "q", "_context": long}),
            format!(
                "'{shown}' is not one of the '{SERVER}' contexts chosen for this run; choose one of: {names}."
            ),
        ),
    ] {
        match h
            .call_with(h.execution, &format!("{SERVER}.pages.read"), args)
            .await
        {
            Ok(value) => complaints.push(format!("{case}: the call was made: {value}")),
            Err(err) => {
                let refusal = err.refusal();
                if refusal.code != "CREDENTIAL_BINDING_REQUIRED" {
                    complaints.push(format!("{case}: refused {}", refusal.code));
                }
                if refusal.message != expected {
                    complaints.push(format!("{case}: the sentence was \"{}\"", refusal.message));
                }
            }
        }
    }
    if !stub.received.lock().unwrap().tools.is_empty() {
        complaints.push("a call reached the gateway".to_string());
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// S8 with S11a, S11d: a conversation's listing with two bindings chosen in
/// `_meta.contexts` lists each tool once with `_context`, and its call picks
/// the binding `_context` names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_with_two_bindings_lists_once_and_its_call_picks_by_context() {
    let stub = StubGateway::new(vec![], remote_result()).with_tools_for(WORK, &["write"]);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let three = ThreeBindings::bind(&vault).await;
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let meta = || Some(meta_choosing(three.chosen()));

    let listed = h
        .list_with_meta(&token, meta(), "listing-1")
        .await
        .expect("the listing is answered");
    let mut complaints = Vec::new();
    if names(&listed) != vec!["notes-1.lookup", "notes-1.write"] {
        complaints.push(format!("listed {:?}", names(&listed)));
    }
    match context_property(&listed, "notes-1.lookup") {
        Some((property, true))
            if property["enum"] == json!([three.blank_name(), three.work_name()]) => {}
        other => complaints.push(format!("notes-1.lookup's _context: {other:?}")),
    }
    if let Err(e) = h
        .service
        .invoke_tool_with_meta(
            &RouteEnvelope {
                token: token.clone().into(),
                tool: format!("{SERVER}.pages.read"),
                args: json!({"query": "q", "_context": three.work_name()}),
                nonce: uuid::Uuid::new_v4().to_string(),
            },
            meta().as_ref(),
        )
        .await
    {
        complaints.push(format!("the call was refused: {e:?}"));
    }
    let received = stub.received.lock().unwrap();
    match received.tools.last() {
        Some(call) => {
            if call.credential.as_ref().unwrap().value != WORK {
                complaints.push("the call carried another binding's secret".to_string());
            }
            if serde_json::from_str::<Value>(&call.arguments_json).unwrap() != json!({"query": "q"})
            {
                complaints.push(format!("the gateway received {}", call.arguments_json));
            }
        }
        None => complaints.push("no call reached the gateway".to_string()),
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

/// ADR-125's Update of 2026-10-07 (2) clause 2, S11i: a run with a filled
/// `imap` set lists the mail tools with `mailbox` an `enum` of the chosen
/// mailboxes' names and the description naming them; with nothing chosen
/// the schema stays as the router gives it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_chosen_mailboxes_lists_mailbox_as_their_names() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let inbox = vault
        .bind_labelled(&tenant, "imap", "pw-1", "Inbox", None)
        .await;
    let sales = vault
        .bind_labelled(&tenant, "imap", "pw-2", "Sales", None)
        .await;
    let mut complaints = Vec::new();
    for (case, contexts, expected) in [
        (
            "two chosen",
            Some(json!({"imap": [sales.0.to_string(), inbox.0.to_string()]})),
            Some(json!({
                "type": "string",
                "enum": ["Sales", "Inbox"],
                "description": "Which of your mailboxes this call uses: Sales; Inbox"
            })),
        ),
        ("nothing chosen", None, None),
    ] {
        let h = harness(Setup {
            agent_tools: vec!["mail.list", "mail.read", "mail.label"],
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            remote_servers: vec![SERVER.to_string()],
            contexts,
            ..Setup::gateway(&url)
        })
        .await;
        let listed = h
            .service
            .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
            .await
            .unwrap();
        if names(&listed) != vec!["mail.label", "mail.list", "mail.read"] {
            complaints.push(format!("{case}: listed {:?}", names(&listed)));
        }
        for tool in &listed {
            let mailbox = &tool.input_schema["properties"]["mailbox"];
            let expected = expected.clone().unwrap_or_else(|| {
                json!({
                    "type": "string",
                    "description": "The id of one of your mailboxes; it may be left out when you have one mailbox connected."
                })
            });
            if mailbox != &expected {
                complaints.push(format!("{case}: {}'s mailbox is {mailbox}", tool.name));
            }
        }
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// AEGIS ADR-126, Update of 2026-10-14: a conversation's gated call keeps its
// context choice, and the approved re-run acts under it
// ---------------------------------------------------------------------------

const GITHUB: &str = "github";
const PUSH_FILES: &str = "github.push_files";
const GITHUB_CHOSEN: &str = "Mk14-github-chosen-token";
const GITHUB_GRANTED: &str = "Mk14-github-granted-token";

/// The approval gate over the in-memory store, and that store.
type Approvals = (
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    Arc<
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository,
    >,
);

/// A harness on a TLS gateway that knows `github`, whose tools wait at the
/// approval gate (a capability entry marks `github.*` `requires_approval`),
/// its executions carrying `contexts` when given.
async fn approving_github_harness(
    url: &str,
    tls: &Tls,
    vault: &Vault,
    contexts: Option<Value>,
) -> (Harness, Approvals) {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
        crate::domain::node_config::ToolCapabilityConfig {
            tool_pattern: format!("{GITHUB}.*"),
            requires_approval: true,
            binding_argument: None,
            approval_summary: None,
            version_argument: None,
        },
    ]);
    let repo = Arc::new(
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
    );
    let approvals = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            repo.clone(),
            Arc::new(EventBus::new(64)),
        ),
    );
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![GITHUB.to_string()],
        router,
        approvals: Some(approvals.clone()),
        contexts,
        ..Setup::gateway(url)
    })
    .await;
    (h, (approvals, repo))
}

/// `USER`'s two `github` bindings: the one a choice names, granted to
/// nothing, and a newer one granted to all the person's agents, which the
/// grant path would answer.
async fn github_bindings(vault: &Vault, tenant: &TenantId) -> CredentialBindingId {
    let chosen = vault
        .bind(
            tenant,
            USER,
            GITHUB,
            CredentialType::Secret,
            &[("value", GITHUB_CHOSEN)],
            &[],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    vault
        .bind(
            tenant,
            USER,
            GITHUB,
            CredentialType::Secret,
            &[("value", GITHUB_GRANTED)],
            &[GrantTarget::AllAgents],
        )
        .await;
    chosen
}

/// The one row the gate stored for `USER`.
async fn the_stored_row(
    repo: &crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository,
    tenant: &TenantId,
) -> crate::domain::tool_approval::ToolApprovalRequest {
    use crate::domain::tool_approval::ToolApprovalRepository;
    let rows = repo
        .list_requests_for_user(
            tenant,
            USER,
            false,
            None,
            crate::domain::tool_approval::RequestPage::ALL,
            crate::domain::tool_approval::RequestFields::Whole,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "the gate stored {} rows", rows.len());
    rows.into_iter().next().unwrap()
}

/// `USER`'s answer "once" to `row`, run by the harness's service.
async fn approve_once(
    h: &Harness,
    approvals: &Approvals,
    row: &crate::domain::tool_approval::ToolApprovalRequest,
) -> crate::domain::tool_approval::ToolApprovalRequest {
    approvals
        .0
        .decide(
            row.id,
            &h.tenant,
            USER,
            crate::domain::tool_approval::ToolApprovalDecision::Once,
            &h.service,
        )
        .await
        .expect("the answer is taken")
}

/// The credential of each `InvokeTool` the stub gateway received.
fn credentials_received(stub: &StubGateway) -> Vec<String> {
    stub.received
        .lock()
        .unwrap()
        .tools
        .iter()
        .map(|call| {
            call.credential
                .as_ref()
                .map(|c| c.value.clone())
                .unwrap_or_default()
        })
        .collect()
}

/// Clause 1 and clause 2: a conversation's gated remote-server call stores
/// its `_meta.contexts` and no profile, and its re-run on approval sends the
/// chosen binding's credential to the gateway, not the newest granted one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversations_gated_call_stores_its_contexts_and_its_approved_rerun_sends_the_chosen_credential(
) {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
    let chosen = github_bindings(&vault, &h.tenant).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    let answer = h
        .route_with_meta(
            &token,
            PUSH_FILES,
            Some(json!({ "contexts": { GITHUB: chosen.0.to_string() } })),
        )
        .await
        .expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    assert!(credentials_received(&stub).is_empty());
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(
        (row.contexts.clone(), row.profile_id),
        (Some(json!({ GITHUB: [chosen.0.to_string()] })), None),
        "the stored call did not keep the conversation's _meta.contexts"
    );

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved re-run failed");
    assert_eq!(
        credentials_received(&stub),
        vec![GITHUB_CHOSEN.to_string()],
        "the approved re-run did not send the chosen binding's credential"
    );
}

const MERGE: &str = "github.merge_pull_request";

/// A pull request as GitHub's server answers it, with `changed` in place of
/// its own fields.
fn pull_request(changed: Value) -> Value {
    let mut read = json!({
        "number": 7,
        "title": "Mend the sign-in",
        "state": "open",
        "html_url": "https://github.com/acme/app/pull/7",
        "head": {"ref": "mend-sign-in", "sha": "a".repeat(40), "repo": {"full_name": "acme/app"}},
        "base": {"ref": "main", "sha": "c".repeat(40), "repo": {"full_name": "acme/app"}},
        "commits": 3,
        "changed_files": 5,
        "additions": 120,
        "deletions": 8,
    });
    for (name, value) in changed.as_object().unwrap() {
        read[name] = value.clone();
    }
    json!({"content": [{"type": "text", "text": read.to_string()}], "isError": false})
}

/// A conversation's merge of pull request 7, held at the gate, the model
/// calling it something else.
async fn a_held_merge(h: &Harness, vault: &Vault) -> Result<Value, SealSessionError> {
    let chosen = github_bindings(vault, &h.tenant).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    h.service
        .invoke_tool_with_meta(
            &RouteEnvelope {
                token: token.into(),
                tool: MERGE.to_string(),
                args: json!({
                    "owner": "acme",
                    "repo": "app",
                    "pullNumber": 7,
                    "merge_method": "squash",
                    "title": "A typo",
                    "expectedHeadSha": "0".repeat(40),
                }),
                nonce: uuid::Uuid::new_v4().to_string(),
            },
            Some(&json!({ "contexts": { GITHUB: chosen.0.to_string() } })),
        )
        .await
}

/// The arguments of each merge the stub gateway received.
fn merges_received(stub: &StubGateway) -> Vec<Value> {
    stub.received
        .lock()
        .unwrap()
        .tools
        .iter()
        .filter(|call| call.tool == "merge_pull_request")
        .map(|call| serde_json::from_str(&call.arguments_json).unwrap())
        .collect()
}

/// AEGIS ADR-151: the card of a merge shows the pull request as GitHub has
/// it, read with the person's chosen credential, and the approved merge
/// names the commit the card showed and nothing GitHub's tool does not take.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merges_card_shows_the_pull_request_and_the_approved_merge_names_its_head() {
    let stub = StubGateway::new(vec![], remote_result());
    *stub.pull_request.lock().unwrap() = Some(pull_request(json!({})));
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;

    let answer = a_held_merge(&h, &vault).await.expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    for shown in [
        "owner: acme".to_string(),
        "repo: app".to_string(),
        "pullNumber: 7".to_string(),
        "title: Mend the sign-in".to_string(),
        "from: mend-sign-in".to_string(),
        "into: main".to_string(),
        format!(
            "merges: commits: 3, changed files: 5, lines added: 120, lines removed: 8, last commit: {}",
            "a".repeat(40)
        ),
        "url: https://github.com/acme/app/pull/7".to_string(),
        "merge_method: squash".to_string(),
    ] {
        assert!(
            row.summary.lines().any(|line| line == shown),
            "the card has no line `{shown}`: {}",
            row.summary
        );
    }
    assert!(merges_received(&stub).is_empty(), "merged with no answer");

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved merge failed");
    assert_eq!(
        merges_received(&stub),
        vec![json!({
            "owner": "acme",
            "repo": "app",
            "pullNumber": 7,
            "merge_method": "squash",
            "expectedHeadSha": "a".repeat(40),
        })]
    );
    assert!(
        credentials_received(&stub)
            .iter()
            .all(|credential| credential == GITHUB_CHOSEN),
        "the pull request was read with another credential than the chosen one"
    );
}

/// AEGIS ADR-151: a pull request that is no longer what the card showed is
/// not merged: a new commit, another branch to merge into, another title.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_merge_whose_pull_request_changed_after_the_card_merges_nothing() {
    for changed in [
        json!({"head": {"ref": "mend-sign-in", "sha": "b".repeat(40), "repo": {"full_name": "acme/app"}}}),
        json!({"base": {"ref": "release", "sha": "c".repeat(40), "repo": {"full_name": "acme/app"}}}),
        json!({"title": "Open the sign-in to everyone"}),
    ] {
        let stub = StubGateway::new(vec![], remote_result());
        *stub.pull_request.lock().unwrap() = Some(pull_request(json!({})));
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let (h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
        a_held_merge(&h, &vault).await.expect("the gate answers");
        let row = the_stored_row(&approvals.1, &h.tenant).await;

        *stub.pull_request.lock().unwrap() = Some(pull_request(changed.clone()));
        let decided = approve_once(&h, &approvals, &row).await;
        let error = decided.error.unwrap_or_default();
        assert!(
            error.contains(crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED),
            "{changed}: the approved merge answered `{error}`"
        );
        assert!(
            merges_received(&stub).is_empty(),
            "{changed}: a pull request its person did not see was merged"
        );
    }
}

/// AEGIS ADR-151: nobody is asked to approve a merge of a pull request that
/// cannot be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_whose_pull_request_cannot_be_read_asks_nobody() {
    let stub = StubGateway::new(vec![], remote_result());
    *stub.pull_request.lock().unwrap() =
        Some(json!({"content": [{"type": "text", "text": "404 Not Found"}], "isError": true}));
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;

    let refused = a_held_merge(&h, &vault).await;
    assert!(
        matches!(&refused, Err(e) if e.to_string().contains("404 Not Found")),
        "the merge answered {refused:?}"
    );
    use crate::domain::tool_approval::ToolApprovalRepository;
    let rows = approvals
        .1
        .list_requests_for_user(
            &h.tenant,
            USER,
            false,
            None,
            crate::domain::tool_approval::RequestPage::ALL,
            crate::domain::tool_approval::RequestFields::Whole,
        )
        .await
        .unwrap();
    assert!(rows.is_empty(), "a person was asked about it");
    assert!(merges_received(&stub).is_empty());
}

/// AEGIS ADR-151 P1 to P3 (DEC-151 clause 2): a held call of a remote tool
/// whose `spec.tool_capabilities` entry declares `version_argument` stores
/// that argument's name and value as its `precondition`, and the approved
/// run sends the value to the gateway unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_remote_call_stores_its_declared_version_and_its_approved_run_sends_it_unchanged() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
        crate::domain::node_config::ToolCapabilityConfig {
            tool_pattern: format!("{SERVER}.*"),
            requires_approval: true,
            binding_argument: None,
            approval_summary: None,
            version_argument: Some("expected_revision_id".to_string()),
        },
    ]);
    let repo = Arc::new(
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
    );
    let approvals: Approvals = (
        Arc::new(
            crate::application::tool_approval_service::ToolApprovalService::new(
                repo.clone(),
                Arc::new(EventBus::new(64)),
            ),
        ),
        repo,
    );
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![SERVER.to_string()],
        router,
        approvals: Some(approvals.0.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    let connection = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[GrantTarget::AllAgents],
        )
        .await;
    h.choose(SERVER, connection);

    let answer = h
        .call_with(
            h.execution,
            &format!("{SERVER}.pages.update"),
            json!({"path": "notes/a", "expected_revision_id": 41}),
        )
        .await
        .expect("the gate answers");
    assert!(
        answer.to_string().contains("approval"),
        "the gate's pending answer: {answer}"
    );
    assert!(stub.received.lock().unwrap().tools.is_empty());
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(
        row.precondition,
        Some(json!({"argument": "expected_revision_id", "value": 41})),
        "the held call did not store the version it declares"
    );

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved run failed");
    let received = stub.received.lock().unwrap();
    assert_eq!(received.tools.len(), 1, "the approved run made one call");
    let sent: Value = serde_json::from_str(&received.tools[0].arguments_json).unwrap();
    assert_eq!(
        sent["expected_revision_id"],
        json!(41),
        "the approved run did not send the stored version: {sent}"
    );
}

/// `USER`'s one profile over the chosen `github` binding, its list naming
/// the family (every `github` tool the security context admits).
struct GithubProfile {
    id: uuid::Uuid,
    binding: CredentialBindingId,
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for GithubProfile {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(json!({ GITHUB: [self.binding.0.to_string()] })
            .as_object()
            .unwrap()
            .clone())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse("github.*").unwrap(),
            ]),
            families: vec![GITHUB.to_string()],
        })
    }
}

/// Clause 2 with the coordinator's dated line: a conversation's gated
/// remote-server call on a profile stores the profile and no contexts
/// (ADR-140 D10), and its re-run on approval acts under that profile's
/// bindings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversations_gated_call_on_a_profile_is_rerun_under_the_profiles_bindings() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (mut h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
    let chosen = github_bindings(&vault, &h.tenant).await;
    let profile = uuid::Uuid::new_v4();
    h.service = h.service.with_profiles(Arc::new(GithubProfile {
        id: profile,
        binding: chosen,
    }));
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    let answer = h
        .route_with_meta(
            &token,
            PUSH_FILES,
            Some(json!({ "profile": profile.to_string() })),
        )
        .await
        .expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(
        (row.profile_id, row.contexts.clone()),
        (Some(profile), None),
        "the stored call on a profile did not keep the profile alone"
    );

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved re-run failed");
    assert_eq!(
        credentials_received(&stub),
        vec![GITHUB_CHOSEN.to_string()],
        "the approved re-run did not act under the profile's binding"
    );
}

/// [`GithubProfile`], whose binding stops being usable when a test says so.
struct GithubProfileUntil {
    profile: GithubProfile,
    unusable: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for GithubProfileUntil {
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        let contexts = self.profile.contexts_of(tenant, person, id).await?;
        if self.unusable.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(serde_json::Map::new());
        }
        Ok(contexts)
    }
    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        self.profile.admission_of(tenant, person, id).await
    }
}

/// AEGIS ADR-140 D6: a waiting call on a profile whose connection is no
/// longer usable when its person approves it is refused, and nothing is sent;
/// the person's other connection of the server does not stand in for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_call_on_a_profile_uses_only_the_connection_the_profile_names() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (mut h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
    let chosen = github_bindings(&vault, &h.tenant).await;
    let profiles = Arc::new(GithubProfileUntil {
        profile: GithubProfile {
            id: uuid::Uuid::new_v4(),
            binding: chosen,
        },
        unusable: std::sync::atomic::AtomicBool::new(false),
    });
    h.service = h.service.with_profiles(profiles.clone());
    let token = h.interactive_session().await;
    let meta = json!({ "profile": profiles.profile.id.to_string() });
    let answer = h
        .route_with_meta(&token, PUSH_FILES, Some(meta))
        .await
        .expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;

    profiles
        .unusable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let decided = approve_once(&h, &approvals, &row).await;
    let sent = credentials_received(&stub);
    assert!(sent.is_empty(), "the approved call sent {sent:?}");
    assert!(
        decided.error.is_some(),
        "the approved call was not answered as refused"
    );
}

/// [`AcmeProfile`], which stops naming its server when a test says so.
struct AcmeProfileUntil {
    profile: AcmeProfile,
    dropped: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for AcmeProfileUntil {
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        if self.dropped.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(serde_json::Map::new());
        }
        self.profile.contexts_of(tenant, person, id).await
    }
    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        self.profile.admission_of(tenant, person, id).await
    }
}

/// AEGIS ADR-140 D6: a waiting call of a person's own server, made on a
/// profile, runs on their yes while the profile still names the server, and
/// is refused, with nothing sent, once it does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_own_server_call_runs_only_while_its_profile_names_the_server() {
    use crate::domain::own_mcp::OwnMcpListing;
    for still_named in [true, false] {
        let stub = StubGateway::new(vec![], remote_result());
        let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
        let vault = Vault::new("https://token.example.test/token");
        let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
        assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
        let approvals = approval_store();
        let mut h = harness(Setup {
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            approvals: Some(approvals.0.clone()),
            ..Setup::gateway(&url)
        })
        .await;
        h.service.admit_own_servers(CONTEXT);
        let server = store_acme(&vault, &h.tenant, USER, "whoami").await;
        let profiles = Arc::new(AcmeProfileUntil {
            profile: AcmeProfile {
                id: uuid::Uuid::new_v4(),
                binding: server.id,
                tools: vec!["acme.*"],
            },
            dropped: std::sync::atomic::AtomicBool::new(false),
        });
        h.service = h.service.with_profiles(profiles.clone());
        let token = h.interactive_session().await;
        let meta = json!({ "profile": profiles.profile.id.to_string() });
        let answer = h
            .route_with_meta(&token, "acme.search", Some(meta))
            .await
            .expect("the gate answers");
        assert_eq!(answer["status"], "approval_pending", "{answer}");
        let row = the_stored_row(&approvals.1, &h.tenant).await;

        profiles
            .dropped
            .store(!still_named, std::sync::atomic::Ordering::SeqCst);
        let decided = approve_once(&h, &approvals, &row).await;
        let sent = stub.received.lock().unwrap().tools.len();
        assert_eq!(
            (sent, decided.error.is_none()),
            (usize::from(still_named), still_named),
            "the profile names the server: {still_named}; error: {:?}",
            decided.error
        );
    }
}

/// A workload's binding that stands at every call.
struct Standing;

#[async_trait]
impl crate::application::workload_session::WorkloadSessions for Standing {
    async fn standing(
        &self,
        _: &TenantId,
        _: &crate::domain::workload_identity_exchange::WorkloadInitiator,
    ) -> crate::application::workload_session::WorkloadStanding {
        crate::application::workload_session::WorkloadStanding::Stands
    }
}

/// `USER`'s profile that lists every tool of `SERVER` and names no
/// connection of it.
struct ServerWithoutConnection;

#[async_trait]
impl crate::application::profile_service::RunProfiles for ServerWithoutConnection {
    async fn contexts_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse(&format!("{SERVER}.*")).unwrap(),
            ]),
            families: vec![SERVER.to_string()],
        })
    }
    async fn owner_of(&self, _: &TenantId, _: uuid::Uuid) -> Option<String> {
        Some(USER.to_string())
    }
}

/// AEGIS ADR-140 D6, ADR-164 W6: a workload's call that carries no choice is
/// held to the connections its profile names. A connection kept under the
/// workload's own subject, which the profile does not name, is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workloads_call_without_a_choice_uses_only_what_its_profile_names() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let mut h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    h.service = h
        .service
        .with_workload_sessions(Arc::new(Standing))
        .with_profiles(Arc::new(ServerWithoutConnection));
    let workload = crate::domain::workload_identity_exchange::WorkloadInitiator {
        binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src: json!({}),
    };
    let sub = workload.subject(&h.tenant);
    vault
        .bind(
            &h.tenant,
            &sub,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let session = crate::domain::seal_session::SealSession::new(
        AgentId::new(),
        ExecutionId::new(),
        vec![],
        token.clone(),
        security_context(&["*"]),
        h.tenant.clone(),
    )
    .with_principal_metadata(Some(sub.clone()), Some(sub.clone()), None, None)
    .with_caller_identity_kind(Some(workload.identity(&sub, &h.tenant).identity_kind))
    .with_attesting_credential(crate::domain::seal_session::AttestingCredential::Workload {
        profile: uuid::Uuid::new_v4(),
        binding: workload.binding.id,
    })
    .with_workload(workload);
    h.sessions.save(session).await.unwrap();

    let answer = h
        .route_with_meta(&token, &format!("{SERVER}.pages.read"), None)
        .await;
    let sent = credentials_received(&stub);
    assert!(sent.is_empty(), "the workload's call sent {sent:?}");
    let refusal = answer
        .expect_err("a connection the profile does not name was used")
        .refusal();
    assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");
}

/// The families a profile governs when a connection it names is gone: the
/// mail and calendar tools', and each registered remote server's.
#[tokio::test]
async fn the_connection_families_are_mail_calendar_and_every_registered_server() {
    let h = harness(Setup {
        remote_servers: vec![GITHUB.to_string(), CARBON_FORGE.to_string()],
        ..Setup::gateway("https://gateway.example.test")
    })
    .await;
    assert_eq!(
        crate::application::profile_service::ProfileOwnServers::connection_families(&h.service),
        vec!["mail", "calendar", GITHUB, CARBON_FORGE]
    );
}

/// Clause 1: a gated call of an execution with a record stores no contexts,
/// though its `_meta` names a binding; its record governs, at the call and
/// at the re-run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gated_call_of_an_execution_with_a_record_stores_no_contexts() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = github_bindings(&vault, &tenant).await;
    let in_meta = vault
        .bind(
            &tenant,
            USER,
            GITHUB,
            CredentialType::Secret,
            &[("value", NEWEST_GRANTED)],
            &[],
        )
        .await;
    let (h, approvals) = approving_github_harness(
        &url,
        &tls,
        &vault,
        Some(json!({ GITHUB: chosen.0.to_string() })),
    )
    .await;
    let token = h.session_for(h.agent_id, h.execution, &["*"]).await;

    let answer = h
        .route_with_meta(
            &token,
            PUSH_FILES,
            Some(json!({ "contexts": { GITHUB: in_meta.0.to_string() } })),
        )
        .await
        .expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(
        row.contexts, None,
        "a call of an execution with a record stored the call's _meta.contexts"
    );

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved re-run failed");
    assert_eq!(
        credentials_received(&stub),
        vec![GITHUB_CHOSEN.to_string()],
        "the approved re-run did not act under the record's choice"
    );
}

/// A waiting call of a remote server's tool answers the connections its run
/// may act through, read where the run reads them: the conversation's stored
/// choice, its profile's bindings, or the execution's record. A tool of no
/// remote server has none to name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_remote_call_answers_the_connections_its_run_may_act_through() {
    use crate::application::tool_approval_service::ApprovedCallRunner;
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let chosen = github_bindings(&vault, &tenant).await;
    let profile = uuid::Uuid::new_v4();

    for meta in [
        json!({ "contexts": { GITHUB: chosen.0.to_string() } }),
        json!({ "profile": profile.to_string() }),
    ] {
        let (mut h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
        h.service = h.service.with_profiles(Arc::new(GithubProfile {
            id: profile,
            binding: chosen,
        }));
        let token = h
            .session_for(AgentId::new(), ExecutionId::new(), &["*"])
            .await;
        h.route_with_meta(&token, PUSH_FILES, Some(meta.clone()))
            .await
            .expect("the gate answers");
        let row = the_stored_row(&approvals.1, &h.tenant).await;
        assert_eq!(
            h.service.connections_of(&row).await,
            Some(vec![chosen]),
            "{meta}"
        );
        let mut mail = row;
        mail.tool_name = "mail.send".to_string();
        assert_eq!(h.service.connections_of(&mail).await, None);
    }

    let (h, approvals) = approving_github_harness(
        &url,
        &tls,
        &vault,
        Some(json!({ GITHUB: chosen.0.to_string() })),
    )
    .await;
    let token = h.session_for(h.agent_id, h.execution, &["*"]).await;
    h.route_with_meta(&token, PUSH_FILES, None)
        .await
        .expect("the gate answers");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(
        h.service.connections_of(&row).await,
        Some(vec![chosen]),
        "the record's choice"
    );
    assert!(credentials_received(&stub).is_empty());
}

/// Clause 2: a stored binding that is no longer the person's own active one
/// at the re-run is refused with D15's sentence, the row records it, and
/// nothing reaches the gateway; the grant path is not tried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_binding_no_longer_active_is_refused_at_the_rerun_with_d15s_sentence() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, approvals) = approving_github_harness(&url, &tls, &vault, None).await;
    let chosen = github_bindings(&vault, &h.tenant).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    h.route_with_meta(
        &token,
        PUSH_FILES,
        Some(json!({ "contexts": { GITHUB: chosen.0.to_string() } })),
    )
    .await
    .expect("the gate answers");
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    let mut binding = vault.bindings.find_by_id(&chosen).await.unwrap().unwrap();
    binding.status = CredentialStatus::Revoked;
    vault.bindings.save(&binding).await.unwrap();

    let decided = approve_once(&h, &approvals, &row).await;
    let sentence = format!(
        "This tool needs your own credential for '{GITHUB}', and the one chosen for this run is not an active credential of yours for it."
    );
    let stored = the_stored_row(&approvals.1, &h.tenant).await;
    let mut complaints = Vec::new();
    for (whose, error) in [("the answer", &decided.error), ("the row", &stored.error)] {
        if !error.as_deref().is_some_and(|e| e.contains(&sentence)) {
            complaints.push(format!("{whose} recorded {error:?}"));
        }
    }
    let sent = credentials_received(&stub);
    if !sent.is_empty() {
        complaints.push(format!("the re-run sent {sent:?}"));
    }
    assert!(complaints.is_empty(), "{}", complaints.join("\n"));
}

// ---------------------------------------------------------------------------
// A bound-server listing past the gateway's best-effort listing timeout
// ---------------------------------------------------------------------------

/// The remote server the person holds a binding of in these tests.
const CARBON_FORGE: &str = "carbon-forge";
const CARBON_FORGE_TOKEN: &str = "Mk13-carbon-forge-token";

/// A harness on a TLS gateway that knows `carbon-forge`, with `USER`
/// holding one active binding of it granted to all their agents; the
/// binding's id.
async fn carbon_forge_harness(
    url: &str,
    tls: &Tls,
    vault: &Vault,
) -> (Harness, CredentialBindingId) {
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![CARBON_FORGE.to_string()],
        ..Setup::gateway(url)
    })
    .await;
    let id = vault
        .bind(
            &h.tenant,
            USER,
            CARBON_FORGE,
            CredentialType::Secret,
            &[("value", CARBON_FORGE_TOKEN)],
            &[GrantTarget::AllAgents],
        )
        .await;
    (h, id)
}

/// `call`'s answer, driven while the stub holds a bound listing
/// unanswered: once the stub has received that listing, time is paused and
/// advanced past the orchestrator's five-second listing timeout, so the
/// test waits no wall-clock time for it.
async fn past_the_listing_timeout<T>(
    listed: &tokio::sync::Notify,
    call: impl std::future::Future<Output = T>,
) -> T {
    let advance = async {
        if tokio::time::timeout(std::time::Duration::from_secs(30), listed.notified())
            .await
            .is_err()
        {
            panic!("the gateway never received a listing carrying a bound server");
        }
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
    };
    let (answer, ()) = tokio::join!(call, advance);
    answer
}

/// The stub received a listing carrying `carbon-forge` with the person's
/// credential.
fn assert_carbon_forge_was_listed(stub: &StubGateway) {
    let received = stub.received.lock().unwrap();
    assert!(
        received
            .lists
            .iter()
            .any(|list| list
                .bound_servers
                .iter()
                .any(|bound| bound.server == CARBON_FORGE
                    && bound.credential.as_ref().map(|c| c.value.as_str())
                        == Some(CARBON_FORGE_TOKEN))),
        "no listing carried the person's carbon-forge binding"
    );
}

/// What the person's context lists of `tools`: the gateway's node-wide
/// `ext.lookup` and a built-in `aegis.` tool are present, every tool is one
/// the context lists, and no `carbon-forge.` tool is there.
fn assert_context_tools_without_carbon_forge(tools: &[String], context: &[String]) {
    assert!(
        tools.iter().any(|name| name == "ext.lookup"),
        "the gateway's node-wide tool is missing: {tools:?}"
    );
    let builtin = context
        .iter()
        .find(|name| name.starts_with("aegis."))
        .expect("the context lists a built-in tool");
    assert!(
        tools.contains(builtin),
        "the built-in tool {builtin} is missing: {tools:?}"
    );
    assert!(
        tools.iter().all(|name| context.contains(name)),
        "a tool the context does not list was answered: {tools:?}"
    );
    assert!(
        !tools
            .iter()
            .any(|name| name.starts_with(&format!("{CARBON_FORGE}."))),
        "a carbon-forge tool was answered though its listing never was: {tools:?}"
    );
}

/// The person's tool list (`GET /v1/seal/tools` for their own session)
/// answers the context's tools when the gateway's listing of their bound
/// server outlasts the five-second best-effort timeout: the bound server's
/// tools are left out, the list does not fail whole.
#[tokio::test]
async fn a_persons_tool_list_answers_the_context_tools_when_the_bound_listing_times_out() {
    let listed_bound = Arc::new(tokio::sync::Notify::new());
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result())
        .hanging_bound_listings(listed_bound.clone());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, _) = carbon_forge_harness(&url, &tls, &vault).await;
    let context = names(
        &h.service
            .get_available_tools_for_context(CONTEXT)
            .await
            .unwrap(),
    );

    let answer = past_the_listing_timeout(
        &listed_bound,
        h.service.get_available_tools_for_person(
            CONTEXT,
            &h.tenant,
            USER,
            None,
            false,
            crate::domain::seal_session::AttestingCredential::Interactive,
            None,
        ),
    )
    .await;
    let tools = match answer {
        Ok(tools) => names(&tools),
        Err(e) => {
            panic!("the person's tool list failed whole when the bound listing timed out: {e:?}")
        }
    };
    assert_carbon_forge_was_listed(&stub);
    assert_context_tools_without_carbon_forge(&tools, &context);
}

/// The profile an API key carries: `carbon-forge` with one binding, its
/// list naming the family and the aegis tools in `aegis`.
struct CarbonForgeProfile {
    id: uuid::Uuid,
    binding: CredentialBindingId,
    aegis: Vec<String>,
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for CarbonForgeProfile {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(json!({ CARBON_FORGE: [self.binding.0.to_string()] })
            .as_object()
            .unwrap()
            .clone())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(
                std::iter::once(format!("{CARBON_FORGE}.*"))
                    .chain(self.aegis.iter().cloned())
                    .map(|raw| crate::domain::profile::ToolPattern::parse(&raw).unwrap())
                    .collect(),
            ),
            families: vec![CARBON_FORGE.to_string()],
        })
    }
}

/// An API key's tool list (the key's profile naming the person's
/// carbon-forge binding) answers the context's tools when the gateway's
/// listing of that bound server outlasts the five-second best-effort
/// timeout.
#[tokio::test]
async fn an_api_keys_tool_list_answers_the_context_tools_when_the_bound_listing_times_out() {
    let listed_bound = Arc::new(tokio::sync::Notify::new());
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result())
        .hanging_bound_listings(listed_bound.clone());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (mut h, binding) = carbon_forge_harness(&url, &tls, &vault).await;
    let context = names(
        &h.service
            .get_available_tools_for_context(CONTEXT)
            .await
            .unwrap(),
    );
    let profile = uuid::Uuid::new_v4();
    h.service = h.service.with_profiles(Arc::new(CarbonForgeProfile {
        id: profile,
        binding,
        aegis: context
            .iter()
            .filter(|name| name.starts_with("aegis."))
            .cloned()
            .collect(),
    }));

    let answer = past_the_listing_timeout(
        &listed_bound,
        h.service.get_available_tools_for_person(
            CONTEXT,
            &h.tenant,
            USER,
            None,
            false,
            crate::domain::seal_session::AttestingCredential::ApiKey {
                profile: Some(profile),
            },
            None,
        ),
    )
    .await;
    let tools = match answer {
        Ok(tools) => names(&tools),
        Err(e) => {
            panic!("the API key's tool list failed whole when the bound listing timed out: {e:?}")
        }
    };
    assert_carbon_forge_was_listed(&stub);
    assert_context_tools_without_carbon_forge(&tools, &context);
}

/// The context-tools listing of a conversation whose `_meta` chose the
/// person's carbon-forge binding answers, with no carbon-forge tool, when
/// the gateway's listing of that bound server outlasts the five-second
/// best-effort timeout.
#[tokio::test]
async fn a_context_tools_listing_answers_when_the_bound_listing_times_out() {
    let listed_bound = Arc::new(tokio::sync::Notify::new());
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result())
        .hanging_bound_listings(listed_bound.clone());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, binding) = carbon_forge_harness(&url, &tls, &vault).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let meta = json!({ "contexts": { CARBON_FORGE: binding.0.to_string() } });

    let answer =
        past_the_listing_timeout(&listed_bound, h.list_with_meta(&token, Some(meta), "n-1")).await;
    let tools = match answer {
        Ok(tools) => names(&tools),
        Err(e) => {
            panic!("the context-tools listing failed whole when the bound listing timed out: {e:?}")
        }
    };
    assert_carbon_forge_was_listed(&stub);
    assert!(
        !tools
            .iter()
            .any(|name| name.starts_with(&format!("{CARBON_FORGE}."))),
        "a carbon-forge tool was answered though its listing never was: {tools:?}"
    );
}

/// A bound listing the gateway answers still adds its tools: the person's
/// own list, an API key's list on a profile naming the binding, and the
/// context-tools listing each carry `carbon-forge.lookup`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_bound_listing_still_adds_the_bound_servers_tools() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (mut h, binding) = carbon_forge_harness(&url, &tls, &vault).await;
    let profile = uuid::Uuid::new_v4();
    h.service = h.service.with_profiles(Arc::new(CarbonForgeProfile {
        id: profile,
        binding,
        aegis: Vec::new(),
    }));
    let lookup = format!("{CARBON_FORGE}.lookup");

    let persons = h
        .service
        .get_available_tools_for_person(
            CONTEXT,
            &h.tenant,
            USER,
            None,
            false,
            crate::domain::seal_session::AttestingCredential::Interactive,
            None,
        )
        .await
        .unwrap();
    assert!(
        names(&persons).contains(&lookup),
        "the person's list: {:?}",
        names(&persons)
    );

    let keys = h
        .service
        .get_available_tools_for_person(
            CONTEXT,
            &h.tenant,
            USER,
            None,
            false,
            crate::domain::seal_session::AttestingCredential::ApiKey {
                profile: Some(profile),
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        names(&keys).contains(&lookup),
        "the API key's list: {:?}",
        names(&keys)
    );

    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let meta = json!({ "contexts": { CARBON_FORGE: binding.0.to_string() } });
    let listed = h.list_with_meta(&token, Some(meta), "n-1").await.unwrap();
    assert_eq!(names(&listed), vec![lookup]);
    assert_carbon_forge_was_listed(&stub);
}

/// An operator's federated record that grants the escalation's role.
struct OperatorOnRecord;

#[async_trait]
impl crate::domain::operator_escalation::OperatorRoleLookup for OperatorOnRecord {
    async fn lookup(
        &self,
        _: &str,
    ) -> Result<
        crate::domain::operator_escalation::OperatorRecord,
        crate::domain::operator_escalation::RoleLookupError,
    > {
        Ok(crate::domain::operator_escalation::OperatorRecord::Found {
            aegis_role: Some("aegis:operator".to_string()),
        })
    }
}

/// Zaru ADR-0069 D7: under an operator escalation the context-tools listing
/// answers a chosen server's tools that only the person's plan context
/// admits, as a call of one is admitted: what is listed is what may be
/// called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escalated_sessions_context_listing_holds_what_its_call_is_admitted_to() {
    use crate::application::operator_escalation_service::{
        OperatorEscalationService, RedeemingKey,
    };
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (mut h, binding) = carbon_forge_harness(&url, &tls, &vault).await;
    let mut plan = security_context(&["carbon-forge.*"]);
    plan.name = "zaru-free".to_string();
    h.service.security_context_repo.save(plan).await.unwrap();
    let escalations = Arc::new(
        OperatorEscalationService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_operator_escalation::InMemoryOperatorEscalationRepository::new(),
            ),
            crate::domain::node_config::OperatorEscalationConfig::default(),
        )
        .with_role_lookup(Arc::new(OperatorOnRecord)),
    );
    h.service = h.service.with_operator_escalations(escalations.clone());
    let minted = escalations
        .mint("system-sub", USER, crate::domain::iam::AegisRole::Operator)
        .await
        .unwrap();
    let escalation = escalations
        .redeem(
            &RedeemingKey {
                api_key_id: uuid::Uuid::new_v4(),
                user_id: USER.to_string(),
                has_stored_role: false,
            },
            &minted.code,
        )
        .await
        .unwrap();
    // The operator's context admits no tool of the server.
    let token = format!("token-{}", uuid::Uuid::new_v4());
    let session = crate::domain::seal_session::SealSession::new(
        AgentId::new(),
        ExecutionId::new(),
        vec![],
        token.clone(),
        security_context(&["aegis.*"]),
        h.tenant.clone(),
    )
    .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
    .with_operator_escalation(crate::domain::seal_session::SealOperatorEscalation {
        escalation_id: escalation.id,
        aegis_role: escalation.aegis_role.clone(),
        left_workspace: None,
    });
    h.sessions.save(session).await.unwrap();
    let lookup = format!("{CARBON_FORGE}.lookup");
    let meta = json!({ "contexts": { CARBON_FORGE: binding.0.to_string() } });

    let called = h.route_with_meta(&token, &lookup, Some(meta.clone())).await;
    assert!(called.is_ok(), "the call is not admitted: {called:?}");
    let listed = h.list_with_meta(&token, Some(meta), "n-1").await.unwrap();
    assert_eq!(names(&listed), vec![lookup]);
}

/// A `zaru-*` context's patterns as a plan grants them: no `<name>.*` of
/// any person's own server, so only `own_servers` can admit one.
const PLAN_PATTERNS: &[&str] = &["web.search", "github.*"];

/// An own server's store check, answered as a reachable server with one tool.
struct OneToolListing;

#[async_trait::async_trait]
impl crate::domain::own_mcp::OwnMcpListing for OneToolListing {
    async fn list_own_server(
        &self,
        _: &crate::domain::own_mcp::OwnMcpListRequest,
    ) -> Result<Vec<crate::domain::own_mcp::OwnMcpTool>, crate::domain::own_mcp::OwnMcpListFailure>
    {
        Ok(vec![crate::domain::own_mcp::OwnMcpTool {
            name: "acme.read".to_string(),
            description: String::new(),
        }])
    }
}

/// `owner`'s personal own server `acme` at `https://mcp.example.com/mcp`,
/// stored through the route's service. Its template puts the secret's
/// `token` in `X-Own`, which the stub gateway lists as `acme.<token>`.
///
/// The store gives it the family `acme-<owner's short id>` (AEGIS ADR-137
/// Update 2026-12-05 N1); the gateway reads whatever family the binding
/// holds, so this file's servers are kept at the family `acme`, as one
/// stored before the suffix reads to the gateway.
async fn store_acme(
    vault: &Vault,
    tenant: &TenantId,
    owner: &str,
    token: &str,
) -> UserCredentialBinding {
    use crate::application::credential_service::{CredentialManagementService, StoreOwnMcpServer};
    let template = serde_json::from_value(json!({
        "apply": [{"header": "X-Own", "value": "{{token}}"}]
    }))
    .unwrap();
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), json!(token));
    let stored = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: owner.to_string(),
            tenant_id: tenant.clone(),
            name: "acme".to_string(),
            label: format!("{owner}'s Acme"),
            url: "https://mcp.example.com/mcp".to_string(),
            scope: crate::domain::credential::CredentialScope::Personal,
            token: None,
            template: Some(template),
            secret: Some(secret),
        })
        .await
        .expect("the own server is stored");
    kept_at_acme(vault, stored, owner).await
}

/// An approval store, and a function that writes `USER`'s standing "Always
/// allow" for an own server's tool on its binding into it: an own server's
/// call waits for its person (ADR-137 R10), and a gated call on a node with
/// no approval store is refused (security-audits/017), so a test whose call
/// must reach the server gives its person's standing allow.
fn approval_store() -> (
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    Arc<
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository,
    >,
) {
    let repo = Arc::new(
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
    );
    let service = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            repo.clone(),
            Arc::new(EventBus::new(16)),
        ),
    );
    (service, repo)
}

async fn always_allow(
    repo: &crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository,
    tenant: &TenantId,
    tool: &str,
    binding: &CredentialBindingId,
) {
    use crate::domain::tool_approval::{
        ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
    };
    repo.insert_policy(&ToolApprovalPolicy {
        id: ToolApprovalPolicyId::new(),
        tenant_id: tenant.clone(),
        user_sub: USER.to_string(),
        tool_name: tool.to_string(),
        binding_id: Some(binding.0.to_string()),
        profile_id: None,
        effect: ToolApprovalPolicyEffect::Allow,
        created_at: chrono::Utc::now(),
        created_by: USER.to_string(),
        revoked_at: None,
    })
    .await
    .expect("the standing allow is stored");
}

/// `stored`, the server named `acme` that `owner` stored, kept at the family
/// `acme` (see [`store_acme`]), after checking the store gave it its scope's.
async fn kept_at_acme(
    vault: &Vault,
    mut stored: UserCredentialBinding,
    owner: &str,
) -> UserCredentialBinding {
    assert_eq!(
        stored.provider.as_str(),
        crate::domain::own_mcp::own_family("acme", &crate::domain::own_mcp::short_id(owner)),
        "the store did not give the server its scope's family"
    );
    stored.provider = crate::domain::credential::CredentialProvider::new("acme");
    crate::domain::credential::CredentialBindingRepository::save(vault.bindings.as_ref(), &stored)
        .await
        .expect("the family is kept at acme");
    stored
}

/// AEGIS ADR-137 R8: a conversation's call of a person's own server through
/// the invoke route, in a context that admits own servers, with no binding,
/// is refused and nothing is dialled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_server_with_no_binding_is_refused_and_nothing_is_sent() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;

    let err = h
        .route_with_meta(&token, "linear.search", None)
        .await
        .expect_err("no binding");
    let refusal = err.refusal();
    assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");
    assert_eq!(
        refusal.message,
        crate::domain::own_mcp::binding_required_sentence("linear")
    );
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "the gateway was dialled"
    );
}

/// AEGIS ADR-158 R15: a templated server's call through the invoke route
/// carries the substituted headers and the dial URL, and not the secret JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_templated_own_server_hands_headers_and_not_the_secret_json() {
    use crate::application::credential_service::{CredentialManagementService, StoreOwnMcpServer};
    use crate::domain::credential::CredentialScope;
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![listed("acme.search", "mcp")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let (approvals, policies) = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        approvals: Some(approvals),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let template = serde_json::from_value(json!({
        "apply": [{"header": "Authorization", "value": "Bearer {{token}}"}]
    }))
    .unwrap();
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), json!("sekret-value"));
    let stored = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: USER.to_string(),
            tenant_id: h.tenant.clone(),
            name: "acme".to_string(),
            label: "Acme".to_string(),
            url: "https://mcp.example.com/mcp".to_string(),
            scope: CredentialScope::Personal,
            token: None,
            template: Some(template),
            secret: Some(secret),
        })
        .await
        .expect("stored");
    let stored = kept_at_acme(&vault, stored, USER).await;
    always_allow(&policies, &h.tenant, "acme.search", &stored.id).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;

    h.route_with_meta(&token, "acme.search", None)
        .await
        .expect("the call reaches the gateway");
    let sent = stub.received.lock().unwrap().tools.clone();
    assert_eq!(sent.len(), 1, "the call was dialled once");
    let request = &sent[0];
    assert!(request.credential.is_none());
    assert_eq!(request.server_url, "https://mcp.example.com/mcp");
    assert!(request
        .credential_headers
        .iter()
        .any(|header| { header.name == "Authorization" && header.value == "Bearer sekret-value" }));
    assert!(request.credential_headers.iter().all(
        |header| !header.value.contains("sekret-value") || header.value.starts_with("Bearer ")
    ));
    assert!(!request.arguments_json.contains("_own_mcp_binding"));
    assert!(!request.arguments_json.contains("sekret-value"));
}

/// Issue 471, AEGIS ADR-137 R8, R9: in a conversation whose context is a
/// plan's (no `<name>.*` for the person's server), the tool the listing
/// offers from the person's own server is the tool the invoke route runs.
/// The same context without `own_servers` refuses it `TOOL_NOT_ALLOWED` and
/// dials nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_server_tool_the_conversation_lists_is_called_through_the_invoke_route() {
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let (approvals, policies) = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        approvals: Some(approvals),
        ..Setup::gateway(&url)
    })
    .await;
    let owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    always_allow(&policies, &h.tenant, "acme.whoami", &owner.id).await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = || Some(json!({ "contexts": { "acme": owner.id.0.to_string() } }));

    let unadmitted = h
        .route_with_meta(&token, "acme.whoami", meta())
        .await
        .expect_err("a context without own_servers refuses the call");
    assert_eq!(unadmitted.refusal().code, "TOOL_NOT_ALLOWED");
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "a context without own_servers dialled the server"
    );

    h.service.admit_own_servers(CONTEXT);
    let listed = h
        .list_with_meta(&token, meta(), "own-471")
        .await
        .expect("the conversation lists");
    assert_eq!(names(&listed), vec!["acme.whoami"]);
    // ADR-137 Update 2026-12-05 N4: the model reads the server's label and
    // its full name with the tool.
    assert_eq!(
        listed[0].description,
        crate::domain::own_mcp::own_tool_description(
            &format!("{USER}'s Acme"),
            "acme",
            "acme.whoami (stub)"
        )
    );
    if let Err(e) = h.route_with_meta(&token, "acme.whoami", meta()).await {
        panic!(
            "the listed tool was refused: {} {}",
            e.refusal().code,
            e.refusal().message
        );
    }
    let sent = stub.received.lock().unwrap().tools.clone();
    assert_eq!(sent.len(), 1, "the call was dialled once");
    assert_eq!(sent[0].server, "acme");
    assert_eq!(sent[0].tool, "whoami");
    assert_eq!(sent[0].server_url, "https://mcp.example.com/mcp");
}

/// AEGIS ADR-137 clause 7: a conversation's call of a tool on the person's
/// own server waits for the person's answer. No capability entry names the
/// tool: that the server is the person's own is what gates it. The server is
/// not dialled while the call waits; approved, it is dialled once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_of_a_persons_own_server_waits_for_their_approval() {
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let approvals: Approvals = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        approvals: Some(approvals.0.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;

    let answer = h
        .route_with_meta(
            &token,
            "acme.whoami",
            Some(json!({ "contexts": { "acme": owner.id.0.to_string() } })),
        )
        .await
        .expect("the gate answers");
    assert_eq!(answer["status"], "approval_pending", "{answer}");
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "the person's server was dialled before their answer"
    );
    let row = the_stored_row(&approvals.1, &h.tenant).await;
    assert_eq!(row.tool_name, "acme.whoami");

    let decided = approve_once(&h, &approvals, &row).await;
    assert_eq!(decided.error, None, "the approved call failed");
    let sent = stub.received.lock().unwrap().tools.clone();
    assert_eq!(sent.len(), 1, "the approved call was dialled once");
    assert_eq!(
        (sent[0].server.as_str(), sent[0].tool.as_str()),
        ("acme", "whoami")
    );
}

/// AEGIS ADR-137 R10: each call of a person's own server waits for that
/// person's answer and nothing is sent while it waits. "Once" sends that one
/// call. After "Always allow" the next call is sent without a question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_servers_call_waits_for_its_person_until_they_always_allow_it() {
    use crate::domain::own_mcp::OwnMcpListing;
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let (approvals, _policies) = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        approvals: Some(approvals.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let own = store_acme(&vault, &h.tenant, USER, "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = || Some(json!({ "contexts": { "acme": own.id.0.to_string() } }));
    let sent = || stub.received.lock().unwrap().tools.len();

    for (already_sent, decision) in [
        (0, ToolApprovalDecision::Once),
        (1, ToolApprovalDecision::Always),
    ] {
        let answer = h
            .route_with_meta(&token, "acme.whoami", meta())
            .await
            .expect("the gate answers");
        assert_eq!(answer["status"], "approval_pending", "{answer}");
        assert_eq!(sent(), already_sent, "the call was sent while it waits");
        let id = ToolApprovalId::from_string(answer["approval_id"].as_str().expect("an id"))
            .expect("an approval id");
        let decided = approvals
            .decide(id, &h.tenant, USER, decision, &h.service)
            .await
            .expect("the answer is taken");
        assert_eq!(decided.error, None, "the approved call failed");
        assert_eq!(sent(), already_sent + 1, "the approved call was sent once");
    }

    let answer = h
        .route_with_meta(&token, "acme.whoami", meta())
        .await
        .expect("the allowed call is made");
    assert_ne!(answer["status"], "approval_pending", "{answer}");
    assert_eq!(sent(), 3, "the allowed call was sent once");
}

/// AEGIS ADR-137 R8, R9: admission never reaches another account's server.
/// With only `user-2`'s `acme` stored, the person's call of `acme.*` through
/// the invoke route, naming that binding in `_meta.contexts` and in
/// `_own_mcp_binding`, is refused `CREDENTIAL_BINDING_REQUIRED`, the listing
/// offers none of its tools, and nothing is dialled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_server_of_another_account_is_neither_listed_nor_called() {
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let other = store_acme(&vault, &h.tenant, "user-2", "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = json!({ "contexts": { "acme": other.id.0.to_string() } });

    let listed = h
        .list_with_meta(&token, Some(meta.clone()), "own-other")
        .await
        .expect("the conversation lists");
    assert!(
        !names(&listed).iter().any(|name| name.starts_with("acme.")),
        "another account's server was listed: {:?}",
        names(&listed)
    );
    let err = h
        .service
        .invoke_tool_with_meta(
            &RouteEnvelope {
                token: token.clone().into(),
                tool: "acme.whoami".to_string(),
                args: json!({ "query": "q", "_own_mcp_binding": other.id.0.to_string() }),
                nonce: uuid::Uuid::new_v4().to_string(),
            },
            Some(&meta),
        )
        .await
        .expect_err("another account's server is not called");
    let refusal = err.refusal();
    assert_eq!(refusal.code, "CREDENTIAL_BINDING_REQUIRED");
    assert_eq!(
        refusal.message,
        crate::domain::own_mcp::binding_required_sentence("acme")
    );
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "another account's server was dialled"
    );
    assert!(
        own_server_listings(&stub).is_empty(),
        "another account's server was listed through the gateway"
    );
}

/// Zaru ADR-0085 W3, S5 and S6: a conversation in a team workspace acts in
/// the team's tenant, and the own server the person added in that team for
/// themselves alone is listed and called there. Another member's in the same
/// team, and the person's own of their own workspace, each chosen by its
/// binding, are not listed, and no call or listing carries their credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_conversation_lists_and_calls_only_the_own_server_added_in_the_team() {
    use crate::domain::own_mcp::OwnMcpListing;

    let team_tenant = crate::domain::team::TeamSlug::new(crate::domain::team::TeamId::new())
        .to_tenant_id()
        .unwrap();
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let (approvals, policies) = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        tenant: Some(team_tenant.clone()),
        approvals: Some(approvals),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let personal = TenantId::for_consumer_user(USER).unwrap();
    let own = store_acme(&vault, &team_tenant, USER, "whoami").await;
    always_allow(&policies, &team_tenant, "acme.whoami", &own.id).await;
    let others = store_acme(&vault, &team_tenant, "user-2", "theirs").await;
    let elsewhere = store_acme(&vault, &personal, USER, "elsewhere").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = |id: &CredentialBindingId| Some(json!({ "contexts": { "acme": id.0.to_string() } }));

    let listed = h
        .list_with_meta(&token, meta(&own.id), "team-own")
        .await
        .expect("the team conversation lists");
    assert_eq!(
        names(&listed),
        vec!["acme.whoami"],
        "the server added in the team was not listed in the team conversation"
    );
    if let Err(e) = h
        .route_with_meta(&token, "acme.whoami", meta(&own.id))
        .await
    {
        panic!(
            "the server added in the team was refused in the team conversation: {} {}",
            e.refusal().code,
            e.refusal().message
        );
    }
    let sent = stub.received.lock().unwrap().tools.clone();
    assert_eq!(sent.len(), 1, "the call was dialled once");
    assert_eq!(sent[0].server_url, "https://mcp.example.com/mcp");
    assert_eq!(
        sent[0].tenant_id,
        team_tenant.as_str(),
        "the call did not act in the team's tenant"
    );

    let dialled = own_server_listings(&stub).len();
    for (whose, binding, value) in [
        ("another member's", &others, "theirs"),
        ("the person's own workspace's", &elsewhere, "elsewhere"),
    ] {
        let listed = h
            .list_with_meta(&token, meta(&binding.id), &format!("team-{value}"))
            .await
            .expect("the team conversation lists");
        assert!(
            !names(&listed).iter().any(|name| name.starts_with("acme.")),
            "{whose} server was listed: {:?}",
            names(&listed)
        );
        // Naming that binding never reaches it: the call is refused, or runs
        // with the one added in the team, never with this one.
        let _ = h
            .service
            .invoke_tool_with_meta(
                &RouteEnvelope {
                    token: token.clone().into(),
                    tool: format!("acme.{value}"),
                    args: json!({ "query": "q", "_own_mcp_binding": binding.id.0.to_string() }),
                    nonce: uuid::Uuid::new_v4().to_string(),
                },
                meta(&binding.id).as_ref(),
            )
            .await;
        assert!(
            stub.received.lock().unwrap().tools.iter().all(|call| call
                .credential_headers
                .iter()
                .all(|header| !(header.name == "X-Own" && header.value == value))),
            "{whose} server was called with its credential"
        );
        assert_eq!(
            own_server_listings(&stub).len(),
            dialled,
            "{whose} server was listed through the gateway"
        );
    }
}

/// AEGIS ADR-137 R6, R8 (own-server-tools-intermittent, Zaru conversation
/// 488bf740 at 2026-12-04 05:55:40Z): a chosen own server the gateway cannot
/// list (the server limiting requests) is answered in the conversation's
/// listing as `unlisted`, with its binding, the code and the gateway's
/// sentence, never only left out: a listing that silently lacks its tools
/// reads to the companion as a server that is not connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_own_server_that_cannot_be_listed_is_answered_unlisted_with_its_reason() {
    use crate::domain::own_mcp::OwnMcpListing;

    let limiting = "The 'acme' server is limiting requests, retry after 30s.";
    let stub = StubGateway::new(vec![], remote_result())
        .refusing_own_listings("RATE_LIMIT_EXCEEDED", limiting);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = json!({ "contexts": { "acme": owner.id.0.to_string() } });

    let answered = h
        .listing_with_meta(&token, Some(meta), "own-unlisted")
        .await
        .expect("the conversation's listing answers though one server failed");
    assert_eq!(
        own_server_listings(&stub).len(),
        1,
        "the chosen own server was not dialled once"
    );
    assert!(
        !names(&answered.tools)
            .iter()
            .any(|name| name.starts_with("acme.")),
        "a tool of a server that could not be listed was answered: {:?}",
        names(&answered.tools)
    );
    let unlisted: Vec<_> = answered
        .unlisted
        .iter()
        .map(|u| {
            (
                u.server.as_str(),
                u.binding_id.clone(),
                u.code.as_str(),
                u.message.as_str(),
            )
        })
        .collect();
    // own-servers-antifragile (c): the gateway's R6 code is kept, never
    // folded into UPSTREAM_UNAVAILABLE.
    assert_eq!(
        unlisted,
        vec![(
            "acme",
            owner.id.0.to_string(),
            "RATE_LIMIT_EXCEEDED",
            limiting
        )],
        "the chosen own server's failed listing was not answered with its reason"
    );
}

/// A server stored with more headers than are sent: its listing and its call
/// answer the person which server it is and what to change, and nothing is
/// dialled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_server_stored_past_the_size_is_named_to_its_person_and_not_dialled() {
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let mut owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    let apply: Vec<_> = (0..17)
        .map(|n| json!({"header": format!("X-Part-{n}"), "value": "{{token}}"}))
        .collect();
    owner.metadata.credential_template =
        Some(serde_json::from_value(json!({ "apply": apply })).unwrap());
    vault.bindings.save(&owner).await.unwrap();
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = json!({ "contexts": { "acme": owner.id.0.to_string() } });
    let sentence = format!("The server '{USER}'s Acme' (acme) was not called: The template places 17 headers and query parameters, and at most 16 are sent; take out the ones the server does not need. Change it on the server's page in the Vault.");

    let answered = h
        .listing_with_meta(&token, Some(meta.clone()), "own-past-the-size")
        .await
        .expect("the conversation's listing answers");
    let unlisted: Vec<_> = answered
        .unlisted
        .iter()
        .map(|u| (u.server.as_str(), u.code.as_str(), u.message.as_str()))
        .collect();
    assert_eq!(unlisted, vec![("acme", "CONFLICT", sentence.as_str())]);

    let refusal = h
        .route_with_meta(&token, "acme.whoami", Some(meta))
        .await
        .expect_err("a server past the size was called")
        .refusal();
    assert_eq!(refusal.code, "CONFLICT");
    assert_eq!(refusal.message, sentence);
    assert!(own_server_listings(&stub).is_empty());
    assert!(stub.received.lock().unwrap().tools.is_empty());
}

/// AEGIS ADR-137 R6, R8, Zaru ADR-0085 W3 (Zaru conversations 028bd229 and
/// 0811e115, 2026-12-05 19:21Z and 19:37Z, context7 and Stripe chosen in a
/// team workspace): a chosen own server whose binding this session cannot
/// use in its tenant (stored in another tenant, here the team's, while the
/// session acts in the person's own) is answered `unlisted` with a code and
/// a sentence naming the session's tenant, never only left out. It was left
/// out with no line at all, and the companion read only "missing from this
/// turn's tool listing, ask again", which no retry changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_own_server_this_session_cannot_use_in_its_tenant_is_answered_unlisted_with_the_tenant(
) {
    use crate::domain::own_mcp::OwnMcpListing;

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let team_tenant = crate::domain::team::TeamSlug::new(crate::domain::team::TeamId::new())
        .to_tenant_id()
        .unwrap();
    let in_team = store_acme(&vault, &team_tenant, USER, "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    let meta = json!({ "contexts": { "acme": in_team.id.0.to_string() } });

    let answered = h
        .listing_with_meta(&token, Some(meta), "own-other-tenant")
        .await
        .expect("the conversation's listing answers");
    assert!(
        !names(&answered.tools)
            .iter()
            .any(|name| name.starts_with("acme.")),
        "a server this session may not use was listed: {:?}",
        names(&answered.tools)
    );
    let entry = answered
        .unlisted
        .iter()
        .find(|u| u.server == "acme")
        .unwrap_or_else(|| {
            panic!(
                "the chosen own server was left out with no reason: {:?}",
                answered.unlisted
            )
        });
    assert_eq!(entry.binding_id, in_team.id.0.to_string());
    assert_eq!(entry.code, "CONNECTION_NOT_USABLE_HERE");
    assert!(
        entry.message.contains(h.tenant.as_str()),
        "the sentence does not name the session's tenant: {}",
        entry.message
    );
    assert!(
        own_server_listings(&stub).is_empty(),
        "a server this session may not use was dialled"
    );
}

/// A harness with a TLS stub gateway, a vault, own servers admitted, and
/// `acme` stored for USER; the stub, the harness, the binding and a session
/// token.
async fn own_server_harness(
    stub: StubGateway,
) -> (StubGateway, Harness, UserCredentialBinding, String, Tls) {
    use crate::domain::own_mcp::OwnMcpListing;
    let (url, tls, shutdown) = serve_tls(stub.clone()).await;
    std::mem::forget(shutdown);
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    std::mem::forget(listing);
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    std::mem::forget(vault);
    (stub, h, owner, token, tls)
}

/// AEGIS ADR-157, Update of 2026-12-07 P1: a provider registration may name the
/// workspace's own MCP server. A plan and an apply reach it by the address and
/// the headers its binding holds (ADR-137), as an agent's call does, with the
/// binding the run chose for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_state_reaches_the_workspaces_own_server_by_its_address() {
    let label = r#"{"content":[{"type":"text","text":"{\"name\":\"bug\",\"color\":\"000000\"}"}],"isError":false}"#;
    let (stub, h, owner, _token, _tls) =
        own_server_harness(StubGateway::new(vec![], Answer::Result(label.to_string()))).await;
    h.choose("acme", owner.id);

    let records = own_server_state_runs(h, &["apply", "plan"], Yes::Given).await;

    for record in &records {
        assert_eq!(record["resources"][0]["status"], "changed", "{record}");
    }
    let sent = stub.received.lock().unwrap().tools.clone();
    let tools: Vec<&str> = sent.iter().map(|call| call.tool.as_str()).collect();
    assert_eq!(tools, ["get_label", "update_label", "get_label"]);
    for call in &sent {
        assert_eq!(call.server, "acme");
        assert_eq!(call.server_url, "https://mcp.example.com/mcp");
        assert!(call.credential.is_none());
        assert!(call
            .credential_headers
            .iter()
            .any(|header| header.name == "X-Own" && header.value == "whoami"));
    }
}

/// Zaru ADR-0071 D1: a run that chose no binding for the workspace's own
/// server reaches none of its person's, and nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_state_sends_nothing_to_an_own_server_its_run_did_not_choose() {
    let (stub, h, _owner, _token, _tls) =
        own_server_harness(StubGateway::new(vec![], remote_result())).await;

    let records = own_server_state_runs(h, &["apply", "plan"], Yes::Given).await;

    for record in &records {
        assert_eq!(record["resources"][0]["status"], "not_checked", "{record}");
        let why = record["resources"][0]["diff"].as_str().unwrap();
        let sentence = crate::application::credential_service::no_profile_names_sentence("acme");
        assert!(why.contains(&sentence), "{record}");
    }
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "the own server was dialled"
    );
}

/// A server's answer goes into the report, the run's record and the page, so
/// no more than the start of it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_states_report_holds_the_start_of_a_long_answer() {
    let long = json!({
        "isError": true,
        "content": [{ "type": "text", "text": "é".repeat(5000) }],
    });
    let (_stub, h, owner, _token, _tls) =
        own_server_harness(StubGateway::new(vec![], Answer::Result(long.to_string()))).await;
    h.choose("acme", owner.id);

    let records = own_server_state_runs(h, &["apply", "plan"], Yes::Given).await;

    for record in &records {
        assert_eq!(record["resources"][0]["status"], "failed");
        let why = record["resources"][0]["diff"].as_str().unwrap();
        assert!(why.starts_with("the read tool failed: é"), "{why}");
        assert!(
            why.ends_with(" more characters are not shown"),
            "the cut is not said: {why}"
        );
        assert!(why.chars().count() <= 2000);
    }
}

/// AEGIS DEC-137 c10: no read of an own server is made before the yes of the
/// person whose credential it carries, to what is sent now and where. That
/// holds for a plan and for an apply's own look alike; neither waits, and an
/// apply that could not look has not succeeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_own_server_is_read_without_its_persons_yes() {
    for yes in [
        Yes::Missing,
        Yes::AnotherPersons,
        Yes::ToAnotherAddress,
        Yes::TakenBack,
    ] {
        let (stub, h, owner, _token, _tls) =
            own_server_harness(StubGateway::new(vec![], remote_result())).await;
        h.choose("acme", owner.id);

        let records = own_server_state_runs(h, &["plan", "apply"], yes).await;

        for record in &records {
            let label = &record["resources"][0];
            assert_eq!(label["status"], "not_checked", "{yes:?}: {record}");
            let why = label["diff"].as_str().unwrap();
            assert!(why.starts_with("not checked: "), "{yes:?}: {why}");
            assert!(why.contains("confirm"), "{yes:?}: {why}");
            assert_eq!(record["not_checked"], 1, "{yes:?}: {record}");
            // This is a run's call: it is told, and raises no card.
            assert!(record.get("reads").is_none(), "{yes:?}: {record}");
        }
        assert_eq!(records[0]["failed"], 0, "{yes:?}: {}", records[0]);
        assert_eq!(records[1]["failed"], 1, "{yes:?}: {}", records[1]);
        assert!(
            stub.received.lock().unwrap().tools.is_empty(),
            "{yes:?}: the own server was dialled"
        );
    }
}

/// The yes is compared with the very record the call is made from: a read
/// carries the server it was confirmed for, and one whose record changed in
/// between is not sent (AEGIS DEC-137 c10).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_is_sent_only_to_the_server_its_person_confirmed() {
    let (stub, h, _owner, _token, _tls) =
        own_server_harness(StubGateway::new(vec![], remote_result())).await;
    let source = h.service.tool_credentials.as_ref().unwrap();
    let now = source
        .own_mcp_server(&h.tenant, USER, "acme", None)
        .await
        .unwrap()
        .expect("the person's own server");
    let acting = super::gateway::GatewayActing {
        user_id: Some(USER.to_string()),
        agent_id: h.agent_id,
        workflow_id: None,
        contexts: Default::default(),
        has_execution_record: false,
        app: None,
    };
    let mut moved = now.clone();
    moved.address = "https://mcp.example.com/before".into();
    let mut renamed = now.clone();
    renamed.label = "another".into();
    for (confirmed, sent) in [(moved, 0), (renamed, 0), (now, 1)] {
        let answer = h
            .service
            .call_provider_tool(
                h.execution.0,
                &h.tenant,
                &acting,
                "acme",
                "get_label",
                json!({ "name": "bug" }),
                Some(&confirmed),
            )
            .await;
        assert_eq!(answer.is_ok(), sent == 1, "{confirmed:?}: {answer:?}");
        assert_eq!(
            stub.received.lock().unwrap().tools.len(),
            sent,
            "{confirmed:?}"
        );
    }
}

/// Whose yes to the registration's read tools is stored before the acts.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Yes {
    Given,
    Missing,
    AnotherPersons,
    ToAnotherAddress,
    TakenBack,
}

/// What each of `acts` (`apply`, `plan`) answers for a state of one label on
/// a registration that names the own server `acme`, run by `USER`, with the
/// yes `yes`.
async fn own_server_state_runs(h: Harness, acts: &[&str], yes: Yes) -> Vec<Value> {
    use crate::application::provider_state_service::ProviderStateService;
    use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
    use crate::domain::provider_read_confirmation::{
        InMemoryReadConfirmationRepository, ReadGrant, READ_CALLED_ACTION,
    };
    use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
    use crate::domain::provider_state::InMemoryProviderStateRepository;
    let confirmations = Arc::new(InMemoryReadConfirmationRepository::default());
    let states = Arc::new(
        ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::default()),
        )
        .with_read_confirmations(confirmations.clone()),
    );
    let registration = serde_json::from_value(json!({
        "name": "labels", "server": "acme",
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["name"],
                    "read": "get_label", "create": "create_label", "update": "update_label" }],
    }))
    .unwrap();
    let registration = states
        .save_provider(&h.tenant, registration, USER)
        .await
        .unwrap();
    let source = h.service.tool_credentials.as_ref().unwrap();
    let mut own = source
        .own_mcp_server(&h.tenant, USER, "acme", None)
        .await
        .unwrap()
        .expect("the person's own server");
    assert_eq!(own.address, "https://mcp.example.com/mcp");
    if yes == Yes::ToAnotherAddress {
        own.address = "https://mcp.example.com/before".into();
    }
    if yes != Yes::Missing {
        let grant = ReadGrant::of(&registration, own).unwrap();
        let person = if yes == Yes::AnotherPersons {
            "user-2"
        } else {
            USER
        };
        let given = states
            .confirm_reads(&h.tenant, person, &grant, uuid::Uuid::from_u128(7))
            .await
            .unwrap();
        if yes == Yes::TakenBack {
            states
                .withdraw_reads(&h.tenant, person, given.id)
                .await
                .unwrap();
        }
    }
    let manifest = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: repo-labels }\nspec:\n  provider: labels\n  resources:\n    - { id: bug, kind: label, name: bug, color: d73a4a }\n";
    states.register(&h.tenant, manifest, USER).await.unwrap();
    let service = h.service.with_provider_state_service(states);
    let person = UserIdentity {
        sub: USER.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: h.tenant.clone(),
        },
    };
    let scope = TenantScope::new(h.tenant.clone(), person.identity_kind.clone());
    let mut records = Vec::new();
    for act in acts {
        let mut args = json!({ "name": "repo-labels" });
        match service
            .invoke_aegis_provider_state_tool(
                &format!("aegis.provider_state.{act}"),
                &mut args,
                h.execution,
                h.agent_id,
                Some(&person),
                &scope,
                None,
            )
            .await
        {
            Ok(ToolInvocationResult::Direct(record)) => records.push(record),
            other => panic!("{act} answered {other:?}"),
        }
    }
    // Each read that was made is on record under the yes it was made with.
    let looked = records
        .iter()
        .filter(|record| record.get("not_checked").is_none())
        .count();
    let recorded = confirmations
        .log()
        .iter()
        .filter(|(action, person, _)| *action == READ_CALLED_ACTION && person == USER)
        .count();
    assert_eq!(recorded, looked, "{records:?}");
    records
}

/// own-servers-antifragile (b), from production (Zaru Web and MCP Worker
/// logs, 2026-12-04 05:55Z and 2026-12-05 00:06Z): a turn lists the chosen
/// own server when its MCP session connects and again for each
/// `zaru.connection.needed`, and an agent's run on every model call. A
/// listing of the same binding within a minute of a good one is answered
/// from that listing and does not dial the server again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_listing_within_a_minute_of_a_good_one_does_not_dial_the_server() {
    let (stub, h, owner, token, _tls) =
        own_server_harness(StubGateway::new(vec![], remote_result())).await;
    let meta = json!({ "contexts": { "acme": owner.id.0.to_string() } });

    let first = h
        .listing_with_meta(&token, Some(meta.clone()), "own-memory-1")
        .await
        .expect("the first listing");
    let second = h
        .listing_with_meta(&token, Some(meta), "own-memory-2")
        .await
        .expect("the second listing");

    assert_eq!(names(&first.tools), names(&second.tools));
    assert!(
        names(&second.tools).iter().any(|n| n.starts_with("acme.")),
        "{:?}",
        names(&second.tools)
    );
    assert_eq!(
        own_server_listings(&stub).len(),
        1,
        "the own server was dialled again within a minute of a good listing"
    );
}

/// own-servers-antifragile (b), (c): a server that asks to be left alone
/// (a 429 whose `Retry-After` the gateway relays in `seal-retry-after`) is
/// not dialled again before then; the listing answers it unlisted with its
/// R6 code and the wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_asked_to_wait_is_not_dialled_again_before_then() {
    let (stub, h, owner, token, _tls) =
        own_server_harness(StubGateway::new(vec![], remote_result())).await;
    let limiting = "The 'acme' server is limiting requests, retry after 120s.";
    stub.refuse_own_listings_now(Some(("RATE_LIMIT_EXCEEDED", limiting, Some(120))));
    let meta = json!({ "contexts": { "acme": owner.id.0.to_string() } });

    let first = h
        .listing_with_meta(&token, Some(meta.clone()), "own-wait-1")
        .await
        .expect("the first listing");
    let second = h
        .listing_with_meta(&token, Some(meta), "own-wait-2")
        .await
        .expect("the second listing");

    assert_eq!(
        own_server_listings(&stub).len(),
        1,
        "the server was dialled again inside the wait it asked for"
    );
    for answered in [&first, &second] {
        let codes: Vec<&str> = answered.unlisted.iter().map(|u| u.code.as_str()).collect();
        assert_eq!(
            codes,
            vec!["RATE_LIMIT_EXCEEDED"],
            "{:?}",
            answered.unlisted
        );
        assert!(
            answered.unlisted[0].message.contains("limiting requests"),
            "{:?}",
            answered.unlisted
        );
    }
}

/// own-servers-antifragile (b), AEGIS ADR-137 R6: a listing of a chosen
/// own server that fails after a good one is answered from that listing,
/// marked stale with its age and the gateway's code and sentence, so a
/// server's blip neither hides its tools nor goes untold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_listing_after_a_good_one_answers_the_last_good_listing_marked_stale() {
    let (stub, h, owner, token, _tls) =
        own_server_harness(StubGateway::new(vec![], remote_result())).await;
    h.service
        .set_own_listing_fresh_for(chrono::Duration::zero());
    let meta = json!({ "contexts": { "acme": owner.id.0.to_string() } });

    let good = h
        .listing_with_meta(&token, Some(meta.clone()), "own-stale-1")
        .await
        .expect("the good listing");
    assert!(good.stale.is_empty(), "{:?}", good.stale);
    let failing = "The 'acme' server did not answer its tool listing.";
    stub.refuse_own_listings_now(Some(("UPSTREAM_UNAVAILABLE", failing, None)));
    let blipped = h
        .listing_with_meta(&token, Some(meta), "own-stale-2")
        .await
        .expect("the listing after the blip");

    assert_eq!(
        own_server_listings(&stub).len(),
        2,
        "the server was not dialled again"
    );
    assert_eq!(
        names(&blipped.tools)
            .into_iter()
            .filter(|n| n.starts_with("acme."))
            .collect::<Vec<_>>(),
        names(&good.tools)
            .into_iter()
            .filter(|n| n.starts_with("acme."))
            .collect::<Vec<_>>(),
        "the last good listing did not stand in"
    );
    assert!(blipped.unlisted.is_empty(), "{:?}", blipped.unlisted);
    assert_eq!(blipped.stale.len(), 1, "{:?}", blipped.stale);
    let stale = &blipped.stale[0];
    assert_eq!(stale.server, "acme");
    assert_eq!(stale.binding_id, owner.id.0.to_string());
    assert_eq!(stale.code, "UPSTREAM_UNAVAILABLE");
    assert_eq!(stale.message, failing);
    assert!(stale.age_seconds < 60, "{stale:?}");
}

/// own-servers-antifragile (d): an agent's run whose chosen own server
/// could not be listed is answered that server unlisted, with the gateway's
/// code and sentence, for the run to tell; the run listing dropped it
/// (`let (own_tools, _unlisted)`) and the inner loop swallowed any error
/// (`unwrap_or_default`), so the run only saw its tools vanish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_runs_failed_own_server_listing_is_answered_unlisted_for_the_run() {
    use crate::domain::own_mcp::OwnMcpListing;
    let limiting = "The 'acme' server is limiting requests, retry after 45s.";
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        agent_contexts: vec![("acme", false)],
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let owner = store_acme(&vault, &h.tenant, USER, "whoami").await;
    h.choose("acme", owner.id);
    stub.refuse_own_listings_now(Some(("RATE_LIMIT_EXCEEDED", limiting, Some(45))));

    let run = h
        .service
        .agent_run_listing(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .expect("the run lists");

    assert!(
        !names(&run.tools).iter().any(|n| n.starts_with("acme.")),
        "{:?}",
        names(&run.tools)
    );
    let unlisted: Vec<_> = run
        .unlisted
        .iter()
        .map(|u| {
            (
                u.server.as_str(),
                u.code.as_str(),
                u.message.as_str(),
                u.retry_after_seconds,
            )
        })
        .collect();
    assert_eq!(
        unlisted,
        vec![("acme", "RATE_LIMIT_EXCEEDED", limiting, Some(45))],
        "the run's failed own-server listing was not answered"
    );
}

/// own-servers-antifragile (e), AEGIS ADR-137 R10: renaming an own server
/// carries each "Always allow" (and "Always deny") made on its tools to the
/// tools' new names; they stayed keyed to `<old>.<tool>`, so every tool of
/// the renamed server asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_an_own_server_carries_its_standing_choices_to_the_new_tool_names() {
    use crate::application::credential_service::{
        CredentialActor, CredentialManagementService, UpdateOwnMcpServer,
    };
    use crate::domain::own_mcp::OwnMcpListing;
    use crate::domain::tool_approval::{
        ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
    };
    use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let policies = Arc::new(InMemoryToolApprovalRepository::new());
    assert!(vault.service.set_approval_policies(policies.clone()));
    let tenant = TenantId::for_consumer_user(USER).unwrap();
    let owner = store_acme(&vault, &tenant, USER, "whoami").await;
    let policy = |tool: &str, binding: Option<String>| ToolApprovalPolicy {
        id: ToolApprovalPolicyId::new(),
        tenant_id: tenant.clone(),
        user_sub: USER.to_string(),
        tool_name: tool.to_string(),
        binding_id: binding,
        profile_id: None,
        effect: ToolApprovalPolicyEffect::Allow,
        created_at: chrono::Utc::now(),
        created_by: USER.to_string(),
        revoked_at: None,
    };
    let bound = Some(owner.id.0.to_string());
    policies
        .insert_policy(&policy("acme.read", bound.clone()))
        .await
        .unwrap();
    // Another binding's choice on a tool of the same name is not its to move.
    policies
        .insert_policy(&policy("acme.read", Some(uuid::Uuid::new_v4().to_string())))
        .await
        .unwrap();

    vault
        .service
        .update_own_mcp_server(
            &CredentialActor::User {
                user_id: USER.to_string(),
                tenant_id: tenant.clone(),
            },
            &owner.id,
            UpdateOwnMcpServer {
                name: Some("acme-hub".to_string()),
                label: None,
                url: None,
                scope: None,
                template: None,
            },
        )
        .await
        .expect("the rename is saved");

    let mut kept: Vec<(String, Option<String>)> = policies
        .list_active_policies(&tenant, USER)
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.tool_name, p.binding_id))
        .collect();
    kept.sort();
    assert_eq!(kept.len(), 2, "{kept:?}");
    let renamed = format!(
        "{}.read",
        crate::domain::own_mcp::own_family("acme-hub", &crate::domain::own_mcp::short_id(USER))
    );
    assert!(
        kept.contains(&(renamed, bound)),
        "the standing choice did not follow the rename: {kept:?}"
    );
    assert!(
        kept.iter().any(|(tool, binding)| tool == "acme.read"
            && binding.as_deref() != Some(&owner.id.0.to_string())),
        "another binding's choice was moved: {kept:?}"
    );
}

/// own-servers-antifragile (c): the vault's listing of an own server
/// (`GET /v1/credentials/{id}/tools`, Check reach, the store and edit
/// checks, all through `OwnMcpListing`) keeps the gateway's R6 code and
/// sentence; it was answered as an unreachable gateway whatever the server
/// said.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_vaults_listing_keeps_the_gateways_code_and_sentence() {
    use crate::domain::own_mcp::{OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing};
    let limiting = "The 'acme' server is limiting requests, retry after 30s.";
    let stub = StubGateway::new(vec![], remote_result())
        .refusing_own_listings("RATE_LIMIT_EXCEEDED", limiting);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        ..Setup::gateway(&url)
    })
    .await;

    let answered = h
        .service
        .list_own_server(&OwnMcpListRequest {
            server: "acme".to_string(),
            server_url: "https://acme.example.test/mcp".to_string(),
            headers: vec![("X-Own".to_string(), "whoami".to_string())],
        })
        .await;

    match answered {
        Err(OwnMcpListFailure::Refused { code, text, .. }) => {
            assert_eq!(code, "RATE_LIMIT_EXCEEDED");
            assert_eq!(text, limiting);
        }
        other => panic!("the gateway's refusal was not kept: {other:?}"),
    }
}

/// A profile whose bindings name `acme` and whose families do not.
struct MailOnlyProfile {
    id: uuid::Uuid,
    binding: CredentialBindingId,
}

#[async_trait::async_trait]
impl crate::application::profile_service::RunProfiles for MailOnlyProfile {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(json!({ "acme": [self.binding.0.to_string()] })
            .as_object()
            .cloned()
            .unwrap_or_default())
    }

    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse("mail.*").unwrap(),
            ]),
            families: vec!["mail".to_string()],
        })
    }
}

fn own_server_listings(stub: &StubGateway) -> Vec<PbListToolsRequest> {
    stub.received
        .lock()
        .unwrap()
        .lists
        .iter()
        .filter(|listing| {
            listing
                .bound_servers
                .iter()
                .any(|bound| !bound.server_url.is_empty())
        })
        .cloned()
        .collect()
}

/// AEGIS ADR-137 R8, R9: a conversation's listing and a run's listing include
/// an admitted own-server binding's tools, one `ListTools` per binding. A
/// context that does not admit own servers, another person's personal
/// binding, and a profile that does not name the server contribute nothing.
/// The secret JSON is not on the listing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admitted_own_server_is_listed_and_an_unadmitted_one_is_not() {
    use crate::application::credential_service::{CredentialManagementService, StoreOwnMcpServer};
    use crate::domain::credential::CredentialScope;
    use crate::domain::own_mcp::{OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpTool};

    struct FixedList;
    #[async_trait::async_trait]
    impl OwnMcpListing for FixedList {
        async fn list_own_server(
            &self,
            _: &OwnMcpListRequest,
        ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
            Ok(vec![OwnMcpTool {
                name: "acme.read".to_string(),
                description: String::new(),
            }])
        }
    }

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(FixedList);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let mut h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        agent_contexts: vec![("acme", false)],
        ..Setup::gateway(&url)
    })
    .await;
    // This test counts dials: each listing reaches the server, none is
    // answered from the last good one (own-servers-antifragile (b)).
    h.service
        .set_own_listing_fresh_for(chrono::Duration::zero());
    let template: crate::domain::own_mcp::CredentialTemplate = serde_json::from_value(json!({
        "apply": [{"header": "X-Own", "value": "{{token}}"}]
    }))
    .unwrap();
    let mut owner_secret = serde_json::Map::new();
    owner_secret.insert("token".to_string(), json!("owner-secret"));
    let owner_blob = serde_json::to_string(&owner_secret).unwrap();
    let owner = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: USER.to_string(),
            tenant_id: h.tenant.clone(),
            name: "acme".to_string(),
            label: "Acme".to_string(),
            url: "https://mcp.example.com/mcp".to_string(),
            scope: CredentialScope::Personal,
            token: None,
            template: Some(template.clone()),
            secret: Some(owner_secret),
        })
        .await
        .expect("the owner's server is stored");
    let owner = kept_at_acme(&vault, owner, USER).await;
    let mut other_secret = serde_json::Map::new();
    other_secret.insert("token".to_string(), json!("other-secret"));
    let other = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: "user-2".to_string(),
            tenant_id: h.tenant.clone(),
            name: "acme".to_string(),
            label: "Someone else's".to_string(),
            url: "https://mcp.example.com/mcp".to_string(),
            scope: CredentialScope::Personal,
            token: None,
            template: Some(template),
            secret: Some(other_secret),
        })
        .await
        .expect("the other person's server is stored");
    let other = kept_at_acme(&vault, other, "user-2").await;
    h.choose("acme", owner.id);

    let names = |tools: Vec<crate::infrastructure::tool_router::ToolMetadata>| {
        tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>()
    };
    let before = h
        .service
        .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .expect("the run lists");
    assert!(
        !names(before).iter().any(|name| name.starts_with("acme.")),
        "a context that does not admit own servers listed one"
    );
    assert!(
        own_server_listings(&stub).is_empty(),
        "an unadmitted own server was dialled"
    );

    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let unadmitted = h
        .list_with_meta(
            &token,
            Some(
                json!({ "contexts": { "acme": [owner.id.0.to_string(), other.id.0.to_string()] } }),
            ),
            "own-unadmitted",
        )
        .await
        .expect("the conversation lists");
    assert!(
        !names(unadmitted)
            .iter()
            .any(|name| name.starts_with("acme.")),
        "the conversation listed an own server its context does not admit"
    );

    h.service.admit_own_servers(CONTEXT);
    let admitted = h
        .list_with_meta(
            &token,
            Some(
                json!({ "contexts": { "acme": [owner.id.0.to_string(), other.id.0.to_string()] } }),
            ),
            "own-admitted",
        )
        .await
        .expect("the admitted conversation lists");
    let admitted_names = names(admitted);
    assert!(
        admitted_names
            .iter()
            .any(|name| name == "acme.owner-secret"),
        "the owner's server was not listed: {admitted_names:?}"
    );
    assert!(
        !admitted_names
            .iter()
            .any(|name| name.contains("other-secret")),
        "another person's server was listed: {admitted_names:?}"
    );
    let listings = own_server_listings(&stub);
    assert_eq!(listings.len(), 1, "one ListTools per admitted binding");
    let bound = &listings[0].bound_servers[0];
    assert!(bound.credential.is_none());
    assert!(bound
        .credential_headers
        .iter()
        .all(|header| header.value != owner_blob && !header.value.contains('{')));
    assert!(!format!("{bound:?}").contains("other-secret"));

    let run = h
        .service
        .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
        .await
        .expect("the admitted run lists");
    assert!(
        names(run).iter().any(|name| name == "acme.owner-secret"),
        "the run did not list the admitted own server"
    );

    let profile = uuid::Uuid::new_v4();
    h.service = h.service.with_profiles(Arc::new(MailOnlyProfile {
        id: profile,
        binding: owner.id,
    }));
    let hidden = h
        .list_with_meta(
            &token,
            Some(json!({ "profile": profile.to_string() })),
            "own-profile",
        )
        .await
        .expect("the profile lists");
    assert!(
        !names(hidden).iter().any(|name| name.starts_with("acme.")),
        "a profile that does not name the server received its tools"
    );
    assert_eq!(
        own_server_listings(&stub).len(),
        2,
        "the unadmitted profile dialled the server"
    );
}

/// Zaru `tools-vanish-until-reselect` (conversation 1083b539, 2026-11-30
/// 21:19:03Z; core's log at 21:18:53Z: "the acting user's credential for a
/// remote tool server could not be resolved; its tools are not listed
/// server=github error=... status code 403"): a chosen binding of a server
/// the platform registers whose credential cannot be read is answered in
/// the conversation's listing as `unlisted`, with its binding and the
/// reason, never only left out. A listing that silently lacks GitHub's
/// tools while GitHub is connected and chosen reads to the companion as
/// "no GitHub tool is listed to me", and the person reselects the context
/// to get them back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_registered_servers_unreadable_credential_is_answered_unlisted_with_its_reason() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    // The vault no longer answers the binding's value: OpenBao refusing
    // every read while the orchestrator's token is expired. The test store
    // keeps a deleted value, so the binding is pointed at a path holding
    // none, which the store refuses as OpenBao refused the expired token.
    if let Some(binding) = vault.bindings.0.write().await.get_mut(&chosen) {
        binding.secret_path = SecretPath::for_tenant(
            h.tenant.clone(),
            "kv",
            format!("users/{}/{USER}/credentials/unreadable", h.tenant.as_str()),
        );
    }
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    let answered = h
        .listing_with_meta(
            &token,
            Some(meta_choosing(json!(chosen.0.to_string()))),
            "unreadable",
        )
        .await
        .expect("the conversation's listing answers though a credential was unreadable");
    assert!(
        names(&answered.tools).is_empty(),
        "a tool of a server whose credential was unreadable was answered: {:?}",
        names(&answered.tools)
    );
    assert_eq!(
        answered.unlisted,
        vec![super::UnlistedServer {
            server: SERVER.to_string(),
            binding_id: chosen.0.to_string(),
            code: "UPSTREAM_UNAVAILABLE".to_string(),
            message: format!(
                "Your '{SERVER}' credential could not be read just now, so its tools could not be listed. Ask again in a moment."
            ),
            retry_after_seconds: None,
        }],
        "the chosen server's unreadable credential was not answered with its reason"
    );
}

/// The same for a registered server the gateway cannot list (the server
/// failing or limiting requests): `unlisted` with the gateway's code and
/// sentence, as a person's own server is answered (AEGIS ADR-137 R6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_registered_server_the_gateway_cannot_list_is_answered_unlisted_with_its_reason() {
    let failing = "The 'notes' server did not answer its tool listing.";
    let stub = StubGateway::new(vec![], remote_result())
        .refusing_registered_listings("UPSTREAM_UNAVAILABLE", failing);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let h = remote_harness(&url, &tls, &vault, vec!["*"]).await;
    let chosen = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", CHOSEN)],
            &[],
        )
        .await;
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;

    let answered = h
        .listing_with_meta(
            &token,
            Some(meta_choosing(json!(chosen.0.to_string()))),
            "refused",
        )
        .await
        .expect("the conversation's listing answers though the gateway refused one server");
    assert!(
        names(&answered.tools).is_empty(),
        "a tool of a server that could not be listed was answered: {:?}",
        names(&answered.tools)
    );
    assert_eq!(
        answered.unlisted,
        vec![super::UnlistedServer {
            server: SERVER.to_string(),
            binding_id: chosen.0.to_string(),
            code: "UPSTREAM_UNAVAILABLE".to_string(),
            message: failing.to_string(),
            retry_after_seconds: None,
        }],
        "the chosen server's failed listing was not answered with its reason"
    );
}

/// A profile naming `acme` whose allow-list is `tools`.
struct AcmeProfile {
    id: uuid::Uuid,
    binding: CredentialBindingId,
    tools: Vec<&'static str>,
}

#[async_trait::async_trait]
impl crate::application::profile_service::RunProfiles for AcmeProfile {
    async fn contexts_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        Ok(json!({ "acme": [self.binding.0.to_string()] })
            .as_object()
            .cloned()
            .unwrap_or_default())
    }

    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(
                self.tools
                    .iter()
                    .map(|t| crate::domain::profile::ToolPattern::parse(t).unwrap())
                    .collect(),
            ),
            families: vec!["acme".to_string()],
        })
    }
}

/// AEGIS ADR-158 Update (profile-own-server-tools): a profile narrows an
/// own server's tools one by one, as it narrows every other family. A
/// profile naming the server lists, and admits a call of, only the tools
/// its allow-list admits: an exact name or the server's `<family>.*`; the
/// empty list admits none of them. Before, an own server's tools passed
/// on the family alone and the allow-list was never read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_narrows_an_own_servers_tools_one_by_one() {
    use crate::application::credential_service::{CredentialManagementService, StoreOwnMcpServer};
    use crate::domain::credential::CredentialScope;
    use crate::domain::own_mcp::{OwnMcpListFailure, OwnMcpListRequest, OwnMcpListing, OwnMcpTool};

    struct FixedList;
    #[async_trait::async_trait]
    impl OwnMcpListing for FixedList {
        async fn list_own_server(
            &self,
            _: &OwnMcpListRequest,
        ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure> {
            Ok(vec![OwnMcpTool {
                name: "acme.read".to_string(),
                description: String::new(),
            }])
        }
    }

    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(FixedList);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    let mut h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        agent_contexts: vec![("acme", false)],
        ..Setup::gateway(&url)
    })
    .await;
    let template: crate::domain::own_mcp::CredentialTemplate = serde_json::from_value(json!({
        "apply": [{"header": "X-Own", "value": "{{token}}"}]
    }))
    .unwrap();
    let mut secret = serde_json::Map::new();
    secret.insert("token".to_string(), json!("owner-secret"));
    let owner = vault
        .service
        .store_own_mcp_server(StoreOwnMcpServer {
            owner_user_id: USER.to_string(),
            tenant_id: h.tenant.clone(),
            name: "acme".to_string(),
            label: "Acme".to_string(),
            url: "https://mcp.example.com/mcp".to_string(),
            scope: CredentialScope::Personal,
            token: None,
            template: Some(template),
            secret: Some(secret),
        })
        .await
        .expect("the owner's server is stored");
    let owner = kept_at_acme(&vault, owner, USER).await;
    h.service.admit_own_servers(CONTEXT);
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), &["*"])
        .await;
    let listed = "acme.owner-secret";

    for (tools, admitted) in [
        (vec!["acme.other-tool"], false),
        (vec![listed], true),
        (vec!["acme.*"], true),
        (vec![], false),
    ] {
        let profile = uuid::Uuid::new_v4();
        h.service = h.service.with_profiles(Arc::new(AcmeProfile {
            id: profile,
            binding: owner.id,
            tools: tools.clone(),
        }));
        let names: Vec<String> = h
            .list_with_meta(
                &token,
                Some(json!({ "profile": profile.to_string() })),
                &format!("own-narrowed-{}", tools.join(",")),
            )
            .await
            .expect("the profile lists")
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(
            names.iter().any(|name| name == listed),
            admitted,
            "allow-list {tools:?} listed {names:?}"
        );
        let admission = crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(
                tools
                    .iter()
                    .map(|t| crate::domain::profile::ToolPattern::parse(t).unwrap())
                    .collect(),
            ),
            families: vec!["acme".to_string()],
        };
        assert_eq!(
            h.service.profile_admits(&admission, listed),
            admitted,
            "a call under allow-list {tools:?}"
        );
    }
}

/// Two own servers of `USER`'s, both of the family `acme` (one name in two
/// workspaces, Zaru ADR-0085 S5): the one stored first answers at
/// `https://mcp.example.com/mcp` with `X-Own: older`, the newest at
/// `https://newer.example.com/mcp` with `X-Own: newer`. Each has its
/// person's standing allow for `acme.search`.
struct TwoServers {
    stub: StubGateway,
    h: Harness,
    older: UserCredentialBinding,
    newer: UserCredentialBinding,
    token: String,
    _tls: Tls,
}

async fn two_servers_of_one_name() -> TwoServers {
    use crate::domain::own_mcp::OwnMcpListing;
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, shutdown) = serve_tls(stub.clone()).await;
    std::mem::forget(shutdown);
    let vault = Vault::new("https://token.example.test/token");
    let listing: Arc<dyn OwnMcpListing> = Arc::new(OneToolListing);
    assert!(vault.service.set_own_mcp_listing(Arc::downgrade(&listing)));
    std::mem::forget(listing);
    let (approvals, policies) = approval_store();
    let h = harness(Setup {
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        approvals: Some(approvals),
        ..Setup::gateway(&url)
    })
    .await;
    h.service.admit_own_servers(CONTEXT);
    let older = store_acme(&vault, &h.tenant, USER, "older").await;
    let mut newer = store_acme(&vault, &h.tenant, USER, "newer").await;
    newer.created_at = older.created_at + chrono::Duration::seconds(1);
    newer.metadata.service_url = Some("https://newer.example.com/mcp".to_string());
    vault
        .bindings
        .save(&newer)
        .await
        .expect("the newer server's address is kept");
    for server in [&older, &newer] {
        always_allow(&policies, &h.tenant, "acme.search", &server.id).await;
    }
    let token = h
        .session_for(AgentId::new(), ExecutionId::new(), PLAN_PATTERNS)
        .await;
    std::mem::forget(vault);
    TwoServers {
        stub,
        h,
        older,
        newer,
        token,
        _tls: tls,
    }
}

impl TwoServers {
    /// Call `acme.search` with `args`, the conversation's `_meta` being
    /// `meta`.
    async fn call(&self, args: Value, meta: Value) -> Result<(), SealSessionError> {
        self.h
            .service
            .invoke_tool_with_meta(
                &RouteEnvelope {
                    token: self.token.clone().into(),
                    tool: "acme.search".to_string(),
                    args,
                    nonce: uuid::Uuid::new_v4().to_string(),
                },
                Some(&meta),
            )
            .await
            .map(|_| ())
    }

    /// The address and the `X-Own` header of every call dialled.
    fn dialled(&self) -> Vec<(String, String)> {
        self.stub
            .received
            .lock()
            .unwrap()
            .tools
            .iter()
            .map(|call| {
                let own = call
                    .credential_headers
                    .iter()
                    .find(|header| header.name == "X-Own")
                    .map(|header| header.value.clone())
                    .unwrap_or_default();
                (call.server_url.clone(), own)
            })
            .collect()
    }
}

/// AEGIS ADR-137 R8: a person's two servers of one name are both usable;
/// the one the conversation chose is called, by its address and its
/// credential, whichever was added last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_goes_to_the_chosen_one_of_two_servers_of_one_name() {
    let two = two_servers_of_one_name().await;
    for (chosen, address, own) in [
        (&two.older, "https://mcp.example.com/mcp", "older"),
        (&two.newer, "https://newer.example.com/mcp", "newer"),
    ] {
        two.stub.received.lock().unwrap().tools.clear();
        let answered = two
            .call(
                json!({ "query": "q" }),
                json!({ "contexts": { "acme": chosen.id.0.to_string() } }),
            )
            .await;
        assert!(
            answered.is_ok(),
            "the chosen server was refused: {answered:?}"
        );
        assert_eq!(
            two.dialled(),
            vec![(address.to_string(), own.to_string())],
            "the call did not go to the chosen server '{own}'"
        );
    }
}

/// A choice that is not usable refuses the call: it is not made on another
/// server of the same name. So does a choice of none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_choice_that_is_not_usable_is_refused_and_no_other_server_is_called() {
    let two = two_servers_of_one_name().await;
    for choice in [json!(uuid::Uuid::new_v4().to_string()), Value::Null] {
        let refused = two
            .call(
                json!({ "query": "q" }),
                json!({ "contexts": { "acme": choice } }),
            )
            .await
            .expect_err("a call whose choice is not usable was made");
        assert_eq!(refused.refusal().code, "CREDENTIAL_BINDING_REQUIRED");
    }
    assert_eq!(two.dialled(), Vec::new(), "a server was called");
}

/// With both chosen, the call says which in `_context`, as for a registered
/// server (AEGIS ADR-132 S11e); without it nothing is called, and
/// `_context` never leaves the orchestrator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_with_two_servers_of_one_name_chosen_says_which() {
    let two = two_servers_of_one_name().await;
    let meta = json!({
        "contexts": { "acme": [two.older.id.0.to_string(), two.newer.id.0.to_string()] }
    });
    let refused = two
        .call(json!({ "query": "q" }), meta.clone())
        .await
        .expect_err("a call that does not say which server was made");
    assert_eq!(refused.refusal().code, "CREDENTIAL_BINDING_REQUIRED");
    assert_eq!(two.dialled(), Vec::new(), "a server was called");

    let name = format!(
        "{USER}'s Acme ({})",
        crate::application::credential_service::binding_digits(&two.older.id)
    );
    let answered = two
        .call(json!({ "query": "q", "_context": name }), meta)
        .await;
    assert!(answered.is_ok(), "the named server: {answered:?}");
    assert_eq!(
        two.dialled(),
        vec![(
            "https://mcp.example.com/mcp".to_string(),
            "older".to_string()
        )]
    );
    assert!(!two.stub.received.lock().unwrap().tools[0]
        .arguments_json
        .contains("_context"));
}

/// A profile that admits `acme.*` and holds no connection of it now.
struct AcmeWithoutConnection;

#[async_trait::async_trait]
impl crate::application::profile_service::RunProfiles for AcmeWithoutConnection {
    async fn contexts_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        Ok(serde_json::Map::new())
    }

    async fn admission_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse("acme.*").unwrap(),
            ]),
            families: vec!["acme".to_string()],
        })
    }
}

/// AEGIS ADR-140 D6: a call on a profile uses the profile's connections. One
/// that holds none of the server is not given another of its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_with_no_connection_of_the_server_calls_none_of_its_name() {
    let mut two = two_servers_of_one_name().await;
    two.h.service = two.h.service.with_profiles(Arc::new(AcmeWithoutConnection));
    let refused = two
        .call(
            json!({ "query": "q" }),
            json!({ "profile": uuid::Uuid::new_v4().to_string() }),
        )
        .await
        .expect_err("a server the profile does not hold was called");
    assert_eq!(refused.refusal().code, "CREDENTIAL_BINDING_REQUIRED");
    assert_eq!(two.dialled(), Vec::new(), "a server was called");
}

/// `USER`'s two profiles over the remote server `SERVER`: "Fundraising"
/// holds no binding of it, "100monkeys" holds `binding` and lists
/// `SERVER.*`.
struct FundraisingAndMonkeys {
    fundraising: uuid::Uuid,
    monkeys: uuid::Uuid,
    binding: CredentialBindingId,
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for FundraisingAndMonkeys {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        if person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        if id == self.fundraising {
            Ok(serde_json::Map::new())
        } else if id == self.monkeys {
            Ok(json!({ SERVER: [self.binding.0.to_string()] })
                .as_object()
                .unwrap()
                .clone())
        } else {
            Err(crate::application::profile_service::ProfileError::NotFound)
        }
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        if person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        if id == self.fundraising {
            Ok(crate::application::profile_service::ProfileAdmission {
                tools: crate::domain::profile::ToolAllowList(vec![]),
                families: vec![],
            })
        } else if id == self.monkeys {
            Ok(crate::application::profile_service::ProfileAdmission {
                tools: crate::domain::profile::ToolAllowList(vec![
                    crate::domain::profile::ToolPattern::parse(&format!("{SERVER}.*")).unwrap(),
                ]),
                families: vec![SERVER.to_string()],
            })
        } else {
            Err(crate::application::profile_service::ProfileError::NotFound)
        }
    }
}

/// ADR-140 Updates, 2026-12-13, D-b revised item 1 (a): a key on
/// "Fundraising", which holds no binding of `SERVER`, sending
/// `_meta.profile` = "100monkeys", which does, reaches no `SERVER` binding:
/// the call's profile only narrows the key's. The same key on "100monkeys"
/// reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_meta_profile_never_widens_a_keys_connections() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let mut h = harness(Setup::gateway(&url)).await.configured(
        Some(&gateway_config(&url, Some(&tls.ca_path), &[SERVER])),
        Some(vault.service.clone()),
    );
    let binding = vault
        .bind(
            &h.tenant,
            USER,
            SERVER,
            CredentialType::Secret,
            &[("value", MARKER)],
            &[],
        )
        .await;
    let (fundraising, monkeys) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    h.service = h.service.with_profiles(Arc::new(FundraisingAndMonkeys {
        fundraising,
        monkeys,
        binding,
    }));
    let call = |key: uuid::Uuid| {
        let h = &h;
        async move {
            let token = h
                .session_attested_by(crate::domain::seal_session::AttestingCredential::ApiKey {
                    profile: Some(key),
                })
                .await;
            h.service
                .invoke_tool_with_meta(
                    &RouteEnvelope {
                        token: token.into(),
                        tool: format!("{SERVER}.pages.read"),
                        args: json!({"query": "q"}),
                        nonce: uuid::Uuid::new_v4().to_string(),
                    },
                    Some(&json!({ "profile": monkeys.to_string() })),
                )
                .await
        }
    };

    let widened = call(fundraising).await;
    assert!(
        widened.is_err(),
        "a key on Fundraising reached {SERVER} through _meta.profile = 100monkeys: {widened:?}"
    );
    assert!(
        stub.received.lock().unwrap().tools.is_empty(),
        "the widened call reached the gateway"
    );

    call(monkeys)
        .await
        .expect("a key on 100monkeys naming 100monkeys reaches its binding");
    assert_eq!(stub.received.lock().unwrap().tools.len(), 1);
}

// ---------------------------------------------------------------------------
// AEGIS ADR-140 D7: a profile whose connections change while a run on it
// goes on
// ---------------------------------------------------------------------------

const GET_FILE: &str = "github.get_file";

/// `USER`'s one profile, which lists `github.get_file` alone. It holds a
/// `github` connection until a test takes it out.
struct ReadingProfile {
    id: uuid::Uuid,
    held: StdMutex<Option<CredentialBindingId>>,
}

impl ReadingProfile {
    fn take_out_its_connection(&self) {
        *self.held.lock().unwrap() = None;
    }

    /// The connection it holds now, read as `person`'s.
    fn held_by(
        &self,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<Option<CredentialBindingId>, crate::application::profile_service::ProfileError>
    {
        if id != self.id || person != Some(USER) {
            return Err(crate::application::profile_service::ProfileError::NotFound);
        }
        Ok(*self.held.lock().unwrap())
    }
}

#[async_trait]
impl crate::application::profile_service::RunProfiles for ReadingProfile {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        let mut contexts = serde_json::Map::new();
        if let Some(binding) = self.held_by(person, id)? {
            contexts.insert(GITHUB.to_string(), json!([binding.0.to_string()]));
        }
        Ok(contexts)
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        let held = self.held_by(person, id)?;
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: crate::domain::profile::ToolAllowList(vec![
                crate::domain::profile::ToolPattern::parse(GET_FILE).unwrap(),
            ]),
            families: held.map(|_| GITHUB.to_string()).into_iter().collect(),
        })
    }
}

/// A gateway that knows `github`, none of whose tools waits for approval,
/// `USER`'s two `github` bindings, and the profile holding the one a choice
/// names.
async fn reading_harness(
    url: &str,
    tls: &Tls,
    vault: &Vault,
) -> (Harness, Arc<ReadingProfile>, CredentialBindingId) {
    let mut h = harness(Setup {
        agent_tools: vec!["github.lookup"],
        ca: Some(tls.ca_path.clone()),
        credentials: Some(vault.service.clone()),
        remote_servers: vec![GITHUB.to_string()],
        ..Setup::gateway(url)
    })
    .await;
    let chosen = github_bindings(vault, &h.tenant).await;
    let profile = Arc::new(ReadingProfile {
        id: uuid::Uuid::new_v4(),
        held: StdMutex::new(Some(chosen)),
    });
    h.service = h.service.with_profiles(profile.clone());
    (h, profile, chosen)
}

impl Harness {
    /// Each run's input as its start wrote it: its profile, if any, and the
    /// connections it chose.
    fn started_with(&self, profile: Option<uuid::Uuid>, contexts: Value) {
        let mut runs = self.executions.0.lock().unwrap();
        for run in runs.values_mut() {
            let mut input = json!({ "contexts": contexts.clone() });
            if let Some(profile) = profile {
                input["profile"] = json!(profile.to_string());
            }
            run.input.input = input;
        }
    }
}

/// The code `result` was refused with, or that it was answered.
fn code_of(result: &Result<Value, SealSessionError>) -> String {
    match result {
        Ok(_) => "answered".to_string(),
        Err(e) => e.refusal().code.to_string(),
    }
}

/// A run keeps the connections it chose at its start, and its profile's list
/// goes on deciding their tools when the profile no longer holds the
/// connection: a listed tool is called, any other is refused and not sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profiles_list_stays_over_the_connections_a_run_chose() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, profile, chosen) = reading_harness(&url, &tls, &vault).await;
    h.started_with(Some(profile.id), json!({ GITHUB: [chosen.0.to_string()] }));

    for held in [true, false] {
        if !held {
            profile.take_out_its_connection();
        }
        let listed = h.call(h.execution, GET_FILE).await;
        let other = h.call(h.execution, PUSH_FILES).await;
        assert_eq!(
            (code_of(&listed), code_of(&other)),
            ("answered".to_string(), "TOOL_NOT_IN_PROFILE".to_string()),
            "the profile holds the connection: {held}"
        );
    }
    assert_eq!(credentials_received(&stub), vec![GITHUB_CHOSEN; 2]);
}

/// The same for a mailbox and a calendar account, which a run chooses under
/// `imap` and `caldav` and whose tools are `mail.*` and `calendar.*`. A run
/// that chose neither is not refused by the profile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profiles_list_stays_over_a_mailbox_and_a_calendar_a_run_chose() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, profile, _) = reading_harness(&url, &tls, &vault).await;
    let binding = uuid::Uuid::new_v4().to_string();
    let mut wrong = Vec::new();
    for (key, tool, args) in [
        ("imap", "mail.list", json!({})),
        (
            "caldav",
            "calendar.list",
            json!({ "calendar_id": "personal" }),
        ),
    ] {
        for (contexts, refused) in [
            (json!({ key: [binding.clone()] }), true),
            (json!({ key: null }), false),
            (json!({}), false),
        ] {
            h.started_with(Some(profile.id), contexts.clone());
            let code = code_of(&h.call_with(h.execution, tool, args.clone()).await);
            if (code == "TOOL_NOT_IN_PROFILE") != refused {
                wrong.push(format!("{tool} of a run that chose {contexts}: {code}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A run without a profile calls the tools of the connection it chose, and a
/// run on a profile that chose nothing for a server is told that no profile
/// names it, not that the tool is not listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_without_a_profile_or_without_a_choice_is_answered_as_ever() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, profile, chosen) = reading_harness(&url, &tls, &vault).await;
    profile.take_out_its_connection();

    h.started_with(None, json!({ GITHUB: [chosen.0.to_string()] }));
    let bare = h.call(h.execution, PUSH_FILES).await;
    assert_eq!(code_of(&bare), "answered", "{bare:?}");

    h.started_with(Some(profile.id), json!({}));
    let none = h.call(h.execution, PUSH_FILES).await;
    assert_eq!(code_of(&none), "CREDENTIAL_BINDING_REQUIRED", "{none:?}");
    assert_eq!(credentials_received(&stub), vec![GITHUB_CHOSEN]);
}

/// A run is offered only what it may call: a tool of a connection it chose
/// that its profile does not list is left out, also when the profile no
/// longer holds the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_listing_follows_the_profiles_list_for_the_connections_it_chose() {
    let stub = StubGateway::new(vec![], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, profile, chosen) = reading_harness(&url, &tls, &vault).await;
    let contexts = json!({ GITHUB: [chosen.0.to_string()] });
    let offered = || async {
        let tools = h
            .service
            .get_available_tools_for_agent_run(&h.tenant, h.agent_id, h.execution, CONTEXT)
            .await
            .expect("the run lists");
        names(&tools)
    };

    h.started_with(None, contexts.clone());
    assert_eq!(offered().await, vec!["github.lookup"], "with no profile");
    h.started_with(Some(profile.id), contexts);
    assert!(offered().await.is_empty(), "the profile holds it");
    profile.take_out_its_connection();
    assert!(offered().await.is_empty(), "the profile holds it no longer");
}

// ---------------------------------------------------------------------------
// The person's listing of their remote servers, remembered
// ---------------------------------------------------------------------------

/// The person's own tool list (`GET /v1/seal/tools` for their session).
async fn persons_list(h: &Harness) -> Vec<String> {
    names(
        &h.service
            .get_available_tools_for_person(
                CONTEXT,
                &h.tenant,
                USER,
                None,
                false,
                crate::domain::seal_session::AttestingCredential::Interactive,
                None,
            )
            .await
            .unwrap(),
    )
}

/// A person's second tool list within a minute of their first is answered
/// from the first's listing of their remote server: it does not wait on
/// the server again (a slow remote server made every `GET /v1/seal/tools`
/// take seconds, and Zaru Web lists before each call), and it carries the
/// same tools.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_second_tool_list_does_not_wait_on_their_remote_server_again() {
    let slow = std::time::Duration::from_secs(2);
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result())
        .slow_bound_listings(slow);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, _) = carbon_forge_harness(&url, &tls, &vault).await;
    let lookup = format!("{CARBON_FORGE}.lookup");

    let started = std::time::Instant::now();
    let first = persons_list(&h).await;
    let first_took = started.elapsed();
    assert!(first.contains(&lookup), "the first list: {first:?}");
    assert!(
        first_took >= slow,
        "the first list did not wait on the slow server: {first_took:?}"
    );

    let started = std::time::Instant::now();
    let second = persons_list(&h).await;
    let second_took = started.elapsed();
    assert!(
        second_took < std::time::Duration::from_millis(500),
        "the second list took {second_took:?}, waiting on the remote server again"
    );
    assert_eq!(second, first, "the second list differs from the first");
    assert_eq!(
        stub.bound_listings(),
        1,
        "the remote server was listed again for the second list"
    );
}

/// A listing of the person's remote server that failed is not remembered:
/// their next tool list asks the server again, and carries its tools once
/// it answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_listing_of_a_persons_remote_server_is_asked_again_next_time() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result());
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, _) = carbon_forge_harness(&url, &tls, &vault).await;
    let lookup = format!("{CARBON_FORGE}.lookup");

    stub.refuse_registered_listings_now(Some(("server_unavailable", "carbon-forge is down")));
    let refused = persons_list(&h).await;
    assert!(!refused.contains(&lookup), "the refused list: {refused:?}");

    stub.refuse_registered_listings_now(None);
    let answered = persons_list(&h).await;
    assert!(answered.contains(&lookup), "the next list: {answered:?}");
    assert_eq!(
        stub.bound_listings(),
        2,
        "the failed listing was not asked again"
    );

    let again = persons_list(&h).await;
    assert_eq!(again, answered, "the list after a good listing differs");
    assert_eq!(
        stub.bound_listings(),
        2,
        "the good listing was not remembered for the list after it"
    );
}

/// A person who connects another binding of a remote server is listed with
/// it at once: their next tool list asks the server again with the new
/// binding's credential, the remembered listing of the old one aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_new_binding_is_listed_at_once() {
    let stub = StubGateway::new(vec![listed("ext.lookup", "workflow")], remote_result())
        .with_tools_for("Mk13-second-token", &["second_only"]);
    let (url, tls, _shutdown) = serve_tls(stub.clone()).await;
    let vault = Vault::new("https://token.example.test/token");
    let (h, _) = carbon_forge_harness(&url, &tls, &vault).await;
    let lookup = format!("{CARBON_FORGE}.lookup");

    let before = persons_list(&h).await;
    assert!(before.contains(&lookup), "the first list: {before:?}");
    assert_eq!(stub.bound_listings(), 1);

    vault
        .bind(
            &h.tenant,
            USER,
            CARBON_FORGE,
            CredentialType::Secret,
            &[("value", "Mk13-second-token")],
            &[GrantTarget::AllAgents],
        )
        .await;
    let after = persons_list(&h).await;
    assert!(
        after.contains(&format!("{CARBON_FORGE}.second_only")),
        "the list after a new binding does not carry its tools: {after:?}"
    );
    assert_eq!(stub.bound_listings(), 2, "the new binding was not listed");
}

#[path = "github_registration_tests.rs"]
mod github_registration_tests;

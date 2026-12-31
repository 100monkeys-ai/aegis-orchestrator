// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the carbon-forge tests (AEGIS ADR-147) share: Carbon Forge behind
//! a loopback SEAL gateway over TLS, answering each tool as Carbon Forge at
//! `76d62e5` answers it and recording every call; the person's binding; and
//! the interpreter's tool invocation service dialling that gateway.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use futures::Stream;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::credential_service::{
    ToolCallActor, ToolCredentialSource,
};
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry;
use aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService;
use aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService;
use aegis_orchestrator_core::domain::agent::{Agent, AgentId, AgentManifest};
use aegis_orchestrator_core::domain::events::ExecutionEvent;
use aegis_orchestrator_core::domain::execution::{
    ContextChoice, Execution, ExecutionId, ExecutionInput, Iteration,
};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::repository::{AgentVersion, WorkflowExecutionRepository};
use aegis_orchestrator_core::domain::execution_token::ExecutionToken;
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::security_context::SecurityContextRepository;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::seal::middleware::SealMiddleware;
use aegis_orchestrator_core::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use aegis_orchestrator_core::infrastructure::seal_gateway_proto::gateway_invocation_service_server::{
    GatewayInvocationService, GatewayInvocationServiceServer,
};
use aegis_orchestrator_core::infrastructure::seal_gateway_proto::{
    CallApiOperationRequest, CallApiOperationResponse, DescribeApiRequest, DescribeApiResponse,
    ExploreApiRequest, ExploreApiResponse, InvokeCliRequest, InvokeCliResponse,
    InvokeToolRequest, InvokeToolResponse, InvokeWorkflowRequest, InvokeWorkflowResponse,
    ListToolsRequest, ListToolsResponse,
};
use aegis_orchestrator_core::infrastructure::tool_router::ToolRouter;

/// The run's person.
pub const PERSON: &str = "the-person";
/// The Carbon Forge binding the run's `contexts` chose.
pub const BINDING: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
/// The bearer token that binding resolves to (a fake).
pub const TOKEN: &str = "nn-test-token";
/// The secret of the run's execution token, minted from that binding (a
/// fake; AEGIS ADR-147 Update `execution-token-2026-10-17` X2).
pub const CHILD_TOKEN: &str = "nn-child-token-of-the-run";
/// The execution token's id in Carbon Forge.
pub const CHILD_TOKEN_ID: &str = "7d1e0c4a-0000-4000-8000-00000000000a";
/// The Carbon Forge instance the run's workspace lives in.
pub const INSTANCE_ID: &str = "1b2c3d4e-0000-4000-8000-00000000000c";
/// The person as a Carbon Forge user: the owner of the run's lane.
pub const NN_USER_ID: &str = "5a5a5a5a-0000-4000-8000-00000000000b";
/// The remote server's name, as `seal_gateway.remote_servers` names it: any
/// name the node gives its Carbon Forge, here one no code knows, so the
/// run's tree server is the configured one and never a literal.
pub const SERVER: &str = "acme-forge";
/// The Carbon Forge workspace the run's tree lives in.
pub const WORKSPACE: &str = "c8b0fadf-176c-418a-a8a4-a148dcf9fd1d";
/// The tree's path in that workspace.
pub const TREE_PATH: &str = "code/aegis-platform-deployment";
/// The tree revision the run was materialized from.
pub const REVISION: i64 = 4242;
/// A lane of the person's own, named at a run's start (AEGIS ADR-149 C2).
pub const LANE: &str = "feature/the-change";

/// The tree server's origin, as its `cortex.ground` answers it: the audience
/// of a run's mint attestation (Carbon Forge ADR-0222 D3).
pub const FORGE_ORIGIN: &str = "https://forge.example.test";

/// This node's SEAL issuer, the deployment's origin (ADR-0222 D5).
pub const SEAL_ISSUER: &str = "https://aegis.example.test";

/// The node's SEAL key, for tests only: it signs a run's mint attestation.
pub const SEAL_PRIVATE_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";

/// [`SEAL_PRIVATE_PEM`]'s public key, which verifies the attestation.
pub const SEAL_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWtpvUNARl+B9DenjbtD\nMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nN\nzjKRElPSp5PDDigKYJePhxPl1bQnrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF\n+Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfd\noNTqhedK2ImTQ0JDFwt5e1c/XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ\n//4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96s\nyQIDAQAB\n-----END PUBLIC KEY-----";
/// The lane's composition as `lanes.get` answers it: 64 lowercase hex.
pub const LANE_COMPOSITION: &str =
    "1f2e3d4c5b6a79881f2e3d4c5b6a79881f2e3d4c5b6a79881f2e3d4c5b6a7988";
/// The lane's composition after someone put a patch on it.
pub const LANE_COMPOSITION_MOVED: &str =
    "8f8e8d8c8b8a89888f8e8d8c8b8a89888f8e8d8c8b8a89888f8e8d8c8b8a8988";

/// `LANE` as `lanes.get` answers it: open, holding two patches, composed as
/// [`LANE_COMPOSITION`].
pub fn lane_open() -> Value {
    lane_open_at(LANE_COMPOSITION)
}

/// [`lane_open`], composed as `hash`.
pub fn lane_open_at(hash: &str) -> Value {
    json!({
        "lane_id": "5c0ffee0-0000-4000-8000-0000000000aa",
        "label": LANE,
        "status": "open",
        "landable": true,
        "composition_hash": hash,
        "conflicts": [],
        "landing_rules": null,
        "created_by": NN_USER_ID,
        "patches": [
            {
                "sequence": 1,
                "status": "live",
                "kind": "tree",
                "path": TREE_PATH,
                "intent": "carbon-forge: the task",
                "delta": { "patches": [{ "entry_path": "README.md" }], "upserts": [], "removals": [] }
            },
            {
                "sequence": 2,
                "status": "live",
                "kind": "tree",
                "path": TREE_PATH,
                "intent": "a second change",
                "delta": { "patches": [], "upserts": [{ "path": "src/new.rs" }], "removals": ["src/old.rs"] }
            }
        ]
    })
}

/// The landing's tool, gated as `aegis.git.land` is.
pub const TREE_LAND_TOOL: &str = "aegis.tree.land";
/// The security context a workflow's landing is evaluated under
/// (`tool_invocation_service/storage.rs` `LANDING_SECURITY_CONTEXT`).
pub const LANDING_CONTEXT: &str = "aegis-system-operator";
/// The README as the tree's revision holds it.
pub const README_BEFORE: &str = "first line\n";
/// The README as the run's agents left it.
pub const README_AFTER: &str = "first line\nsecond line\n";

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The lane a run's change is written to: one of its own, named for it.
pub fn lane_of(run: uuid::Uuid) -> String {
    format!("carbon-forge-{run}")
}

// ===========================================================================
// The loopback gateway, answering as Carbon Forge answers
// ===========================================================================

/// How the stub answers one tool.
#[derive(Clone)]
pub enum Answer {
    /// The tool's result.
    Result(Value),
    /// The server's own error, relayed as the gateway relays a remote
    /// tool's error: `REMOTE_TOOL_ERROR` with its text.
    RemoteError(String),
    /// The server's call limit, relayed as the gateway relays an HTTP 429:
    /// `RATE_LIMIT_EXCEEDED` with the seconds the server asked to wait.
    RateLimited(u64),
    /// The server did not answer the gateway, or answered 5xx: the
    /// gateway's refusal code for it.
    Unavailable(&'static str),
    /// Nothing until another call is waiting too, then the answer; an error
    /// when none comes in time.
    Together(Arc<tokio::sync::Barrier>, Box<Answer>),
    /// A result per call, in order; the last answers every later call.
    Sequence(Arc<Mutex<std::collections::VecDeque<Value>>>),
    /// The answer to each call's own arguments, as Carbon Forge answers a
    /// tool whose result depends on them.
    By(Arc<dyn Fn(&Value) -> Answer + Send + Sync>),
}

impl Answer {
    /// The results `values`, one per call, the last repeated.
    pub fn sequence(values: impl IntoIterator<Item = Value>) -> Self {
        Self::Sequence(Arc::new(Mutex::new(values.into_iter().collect())))
    }

    /// The answer `answer_to` gives each call's arguments.
    pub fn by(answer_to: impl Fn(&Value) -> Answer + Send + Sync + 'static) -> Self {
        Self::By(Arc::new(answer_to))
    }
}

#[derive(Clone, Default)]
pub struct StubGateway {
    /// By the tool's name on the server (`trees.put`, `lanes.land`, ...).
    pub answers: HashMap<String, Answer>,
    pub calls: Arc<Mutex<Vec<InvokeToolRequest>>>,
}

#[tonic::async_trait]
impl GatewayInvocationService for StubGateway {
    async fn invoke_workflow(
        &self,
        _req: tonic::Request<InvokeWorkflowRequest>,
    ) -> Result<tonic::Response<InvokeWorkflowResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn invoke_cli(
        &self,
        _req: tonic::Request<InvokeCliRequest>,
    ) -> Result<tonic::Response<InvokeCliResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn explore_api(
        &self,
        _req: tonic::Request<ExploreApiRequest>,
    ) -> Result<tonic::Response<ExploreApiResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn call_api_operation(
        &self,
        _req: tonic::Request<CallApiOperationRequest>,
    ) -> Result<tonic::Response<CallApiOperationResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn describe_api(
        &self,
        _req: tonic::Request<DescribeApiRequest>,
    ) -> Result<tonic::Response<DescribeApiResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not exercised"))
    }
    async fn list_tools(
        &self,
        _req: tonic::Request<ListToolsRequest>,
    ) -> Result<tonic::Response<ListToolsResponse>, tonic::Status> {
        Ok(tonic::Response::new(ListToolsResponse { tools: vec![] }))
    }
    async fn invoke_tool(
        &self,
        req: tonic::Request<InvokeToolRequest>,
    ) -> Result<tonic::Response<InvokeToolResponse>, tonic::Status> {
        let call = req.into_inner();
        let answer = match self.answers.get(&call.tool).cloned() {
            Some(Answer::By(answer_to)) => Some(answer_to(
                &serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null),
            )),
            other => other,
        };
        self.calls.lock().unwrap().push(call);
        let answer = match answer {
            Some(Answer::Sequence(values)) => {
                let mut values = values.lock().unwrap();
                let value = if values.len() > 1 {
                    values.pop_front()
                } else {
                    values.front().cloned()
                };
                value.map(Answer::Result)
            }
            other => other,
        };
        let answer = match answer {
            Some(Answer::Together(others, then)) => {
                let met = tokio::time::timeout(std::time::Duration::from_secs(5), others.wait());
                if met.await.is_err() {
                    return Err(tonic::Status::deadline_exceeded(
                        "no other call came while this one waited",
                    ));
                }
                Some(*then)
            }
            other => other,
        };
        match answer {
            Some(Answer::Result(value)) => Ok(tonic::Response::new(InvokeToolResponse {
                result_json: value.to_string(),
                grounding_json: String::new(),
            })),
            Some(Answer::RemoteError(message)) => {
                let mut status = tonic::Status::invalid_argument(message);
                status
                    .metadata_mut()
                    .insert("seal-refusal-code", "REMOTE_TOOL_ERROR".parse().unwrap());
                Err(status)
            }
            Some(Answer::RateLimited(seconds)) => {
                let mut status = tonic::Status::resource_exhausted(format!(
                    "The '{SERVER}' server is limiting requests."
                ));
                let metadata = status.metadata_mut();
                metadata.insert("seal-refusal-code", "RATE_LIMIT_EXCEEDED".parse().unwrap());
                metadata.insert("seal-retry-after", seconds.to_string().parse().unwrap());
                Err(status)
            }
            Some(Answer::Unavailable(code)) => {
                let mut status =
                    tonic::Status::unavailable(format!("The '{SERVER}' server did not answer."));
                status
                    .metadata_mut()
                    .insert("seal-refusal-code", code.parse().unwrap());
                Err(status)
            }
            Some(Answer::Sequence(_)) => unreachable!("a sequence answers its values"),
            Some(Answer::By(_)) => unreachable!("an answer by arguments answers them"),
            Some(Answer::Together(..)) => unreachable!("its own answer was taken"),
            None => Ok(tonic::Response::new(InvokeToolResponse {
                result_json: "{}".to_string(),
                grounding_json: String::new(),
            })),
        }
    }
}

/// Serve `stub` over TLS on a loopback port with a throwaway certificate
/// for `localhost`: the `https` URL, the CA file and a shutdown handle.
pub async fn serve_tls(
    stub: StubGateway,
    dir: &std::path::Path,
) -> (String, PathBuf, oneshot::Sender<()>) {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("throwaway certificate");
    let ca_path = dir.join("gateway-ca.crt");
    std::fs::write(&ca_path, generated.cert.pem()).unwrap();
    let identity = tonic::transport::Identity::from_pem(
        generated.cert.pem(),
        generated.signing_key.serialize_pem(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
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
    (format!("https://localhost:{port}"), ca_path, tx)
}

/// The recorded `trees.materialize` answer for the run's revision
/// (`catalog-substrate.ts` 584-598 at `76d62e5`): one file, no signed URL
/// (an fs store), so its bytes are read with `blobs.get`.
pub fn materialized() -> Value {
    json!({
        "tree_id": "8a1f3b2c-0000-4000-8000-000000000001",
        "path": TREE_PATH,
        "current_revision_id": REVISION,
        "revision_id": REVISION,
        "url_expires_at": null,
        "entries": [{
            "path": "README.md",
            "mode": "100644",
            "size": README_BEFORE.len(),
            "sha256": sha256_hex(README_BEFORE.as_bytes()),
            "url": null
        }],
        "next_offset": null
    })
}

/// [`materialized`] as Carbon Forge answers a call with `args`: on a lane,
/// each page names the composition its entries were read at.
pub fn materialized_for(args: &Value) -> Value {
    let mut page = materialized();
    if args["lane"].is_string() {
        page["composition_hash"] = json!(LANE_COMPOSITION);
    }
    page
}

/// The run's tree's submodule link (Carbon SCM R3.12): its path, the commit
/// its reference's cut renders to, and the reference, a tree of the
/// workspace `LINK_WORKSPACE` at a cut (ITEM-1112).
pub const LINK_PATH: &str = "vendor/aegis-proto";
pub const LINK_COMMIT: &str = "a48f948c3ae19e81b9d835ef9dab0facc4c3a1eb";
pub const LINK_WORKSPACE: &str = "aegis-architecture";
pub const LINK_REF: &str = "tree:aegis-architecture/repos/aegis-proto@batch-13d-aegis-proto";

/// The file the link's referenced cut holds, at its path under the link.
pub const PROTO_FILE: &str = "vendor/aegis-proto/Cargo.toml";
pub const PROTO_BYTES: &str = "[package]\nname = \"aegis-orchestrator-proto\"\n";

/// [`materialized`] with the submodule link at `LINK_PATH`, as
/// `trees.materialize` answers it (Carbon SCM R3.31); with `recurse`, the
/// referenced cut's file follows under the link's path, marked `within` it
/// (R3.32).
pub fn materialized_with_link(recurse: bool) -> Value {
    let mut answer = materialized();
    let entries = answer["entries"].as_array_mut().unwrap();
    entries.push(json!({
        "path": LINK_PATH,
        "mode": "160000",
        "size": 0,
        "sha256": null,
        "commit": LINK_COMMIT,
        "ref": LINK_REF,
        "url": null
    }));
    if recurse {
        entries.push(json!({
            "path": PROTO_FILE,
            "mode": "100644",
            "size": PROTO_BYTES.len(),
            "sha256": sha256_hex(PROTO_BYTES.as_bytes()),
            "url": null,
            "within": LINK_PATH
        }));
    }
    answer
}

/// `trees.materialize` of a tree holding the link: the referenced cut's
/// entries only to a call that asks for them with `recurse`.
pub fn materialize_with_link() -> Answer {
    Answer::by(|args| {
        Answer::Result(materialized_with_link(
            args["recurse"].as_bool() == Some(true),
        ))
    })
}

/// `blobs.get` answering `bytes` in one part.
pub fn blob_part(bytes: &str) -> Value {
    json!({
        "sha256": sha256_hex(bytes.as_bytes()),
        "byte_size": bytes.len(),
        "offset": 0,
        "length": bytes.len(),
        "eof": true,
        "content_base64": base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            bytes
        )
    })
}

/// The hash of the lane's drift report [`drift_report`] answers.
pub const DRIFT_REPORT_SHA256: &str =
    "9b3e0c1d5f2a4e6b8c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0f1a2b";

/// One finding of a drift report: `symbol` in `src/deploy.ts`, re-signed on
/// the lane in a governed seam, of `class`.
pub fn drift_finding(class: &str, symbol: &str) -> Value {
    json!({
        "class": class,
        "tree": TREE_PATH,
        "path": "src/deploy.ts",
        "symbol": symbol,
        "kind": "function",
        "from_signature": format!("{symbol}(env: string): Promise<void>"),
        "to_signature": format!("{symbol}(env: string, dryRun: boolean): Promise<void>"),
        "records": [{ "path": "adrs/0120-deploys", "updated_on_lane": false }],
        "callers": 3
    })
}

/// The run's lane's drift report holding `findings` and `pending`, as
/// `symbols.drift` answers it (Carbon Forge `catalog-semantics.ts` 404 to
/// 440 at `ba9c2f33`, ADR-0207).
pub fn drift_report_of(run: uuid::Uuid, findings: Vec<Value>, pending: Vec<Value>) -> Value {
    json!({
        "lane": lane_of(run),
        "composition_hash": "4c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d",
        "report_sha256": DRIFT_REPORT_SHA256,
        "findings": findings,
        "pending": pending,
        "governed_rows": 1
    })
}

/// The run's lane's drift report: one seam re-signed with no governing page
/// patched on the lane, nothing pending.
pub fn drift_report(run: uuid::Uuid) -> Value {
    drift_report_of(
        run,
        vec![drift_finding("seam_changed_without_record", "deploy")],
        vec![],
    )
}

/// Carbon Forge as the tests need it: the run's revision, a blob store, a
/// lane and a landing answering as `catalog.ts` 2774-2910 answers.
pub fn nuclear_notes(run: uuid::Uuid) -> StubGateway {
    let mut answers = HashMap::new();
    answers.insert(
        "trees.materialize".to_string(),
        Answer::by(|args| Answer::Result(materialized_for(args))),
    );
    answers.insert("lanes.get".to_string(), Answer::Result(lane_open()));
    answers.insert(
        "blobs.put".to_string(),
        Answer::Result(json!({
            "sha256": sha256_hex(README_AFTER.as_bytes()),
            "byte_size": README_AFTER.len(),
            "deduped": false
        })),
    );
    answers.insert(
        "lanes.create".to_string(),
        Answer::Result(
            json!({ "lane_id": "5c0ffee0-0000-4000-8000-000000000002", "label": lane_of(run) }),
        ),
    );
    answers.insert(
        "trees.put".to_string(),
        Answer::Result(json!({
            "lane": lane_of(run),
            "sequence": 1,
            "tree_id": "8a1f3b2c-0000-4000-8000-000000000001",
            "path": TREE_PATH,
            "base_revision_id": REVISION,
            "upserts": 1,
            "removals": 0
        })),
    );
    // AEGIS ADR-147 Update `execution-token-2026-10-17` X2, X4: the
    // workspace's grounding, the mint and the revoke, as `cortex.server.ts`
    // and `catalog-tokens.ts` at nuclear-notes 86d8d4ef answer them.
    answers.insert(
        "cortex.ground".to_string(),
        Answer::Result(json!({
            "instance": { "id": INSTANCE_ID, "slug": "main" },
            "origin": FORGE_ORIGIN,
            "you": {
                "userId": NN_USER_ID,
                "currentWorkspace": { "id": WORKSPACE, "slug": "aegis-architecture" }
            }
        })),
    );
    answers.insert(
        "tokens.mint_execution".to_string(),
        Answer::Result(json!({
            "token_id": CHILD_TOKEN_ID,
            "parent_token_id": "0f0f0f0f-0000-4000-8000-00000000000d",
            "execution_id": run,
            "instance_id": INSTANCE_ID,
            "workspace_id": WORKSPACE,
            "tree_path": TREE_PATH,
            "lane_label": lane_of(run),
            "role_cap": "inherit",
            "tools": [],
            "expires_at": "2026-10-18T00:00:00.000Z",
            "secret": CHILD_TOKEN
        })),
    );
    answers.insert(
        "tokens.revoke_execution".to_string(),
        Answer::Result(json!({
            "token_id": CHILD_TOKEN_ID,
            "revoked": true,
            "already_revoked": false
        })),
    );
    // AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`: the
    // lane's drift report (Carbon Forge ADR-0207).
    answers.insert(
        "symbols.drift".to_string(),
        Answer::Result(drift_report(run)),
    );
    answers.insert(
        "lanes.land".to_string(),
        Answer::Result(json!({
            "lane": lane_of(run),
            "changeset_id": "c4a9e5e1-0000-4000-8000-000000000003",
            "intent": format!("lane {}: carbon-forge: the task", lane_of(run)),
            "created_at": "2026-10-17T00:00:00.000Z",
            "entity_count": 1,
            "results": []
        })),
    );
    StubGateway {
        answers,
        calls: Arc::default(),
    }
}

// ===========================================================================
// Test doubles
// ===========================================================================

/// The person's Carbon Forge binding, resolved only for the binding the
/// run chose; and the runs' execution tokens, kept by person and execution
/// id as the secret store keeps them (X3).
#[derive(Default)]
pub struct OneBinding {
    pub children: Mutex<HashMap<(String, uuid::Uuid), ExecutionToken>>,
}

impl OneBinding {
    /// The binding, with `run` of `PERSON` holding its execution token, as a
    /// start that minted it leaves it.
    pub fn holding_child(run: uuid::Uuid) -> Self {
        let binding = Self::default();
        binding.children.lock().unwrap().insert(
            (PERSON.to_string(), run),
            ExecutionToken {
                token_id: CHILD_TOKEN_ID.to_string(),
                secret: SensitiveString::new(CHILD_TOKEN.to_string()),
                user_id: NN_USER_ID.to_string(),
            },
        );
        binding
    }

    /// Whether `run` of `PERSON` holds an execution token.
    pub fn holds_child(&self, run: uuid::Uuid) -> bool {
        self.children
            .lock()
            .unwrap()
            .contains_key(&(PERSON.to_string(), run))
    }
}

#[async_trait]
impl ToolCredentialSource for OneBinding {
    async fn tool_server_credential(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        let chosen =
            matches!(actor.context, ContextChoice::Binding(id) if id.0.to_string() == BINDING);
        Ok((server == SERVER && actor.user_id == PERSON && chosen)
            .then(|| SensitiveString::new(TOKEN.to_string())))
    }

    async fn store_execution_token(
        &self,
        _tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
        token: &ExecutionToken,
    ) -> anyhow::Result<()> {
        self.children
            .lock()
            .unwrap()
            .insert((user_id.to_string(), execution_id), token.clone());
        Ok(())
    }

    async fn execution_token(
        &self,
        _tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ExecutionToken>> {
        Ok(self
            .children
            .lock()
            .unwrap()
            .get(&(user_id.to_string(), execution_id))
            .cloned())
    }

    async fn delete_execution_token(
        &self,
        _tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.children
            .lock()
            .unwrap()
            .remove(&(user_id.to_string(), execution_id));
        Ok(())
    }
}

pub struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(
        &self,
        _e: aegis_orchestrator_core::domain::events::StorageEvent,
    ) {
    }
}

/// No agent execution exists: the steps under test are the interpreter's.
pub struct NoExecutions;

#[async_trait]
impl ExecutionService for NoExecutions {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
    ) -> Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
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
    async fn get_execution_unscoped(&self, _id: ExecutionId) -> Result<Execution> {
        anyhow::bail!("execution not found")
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
        _: Option<aegis_orchestrator_core::domain::workflow::WorkflowId>,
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
        _: aegis_orchestrator_core::domain::execution::LlmInteraction,
    ) -> Result<()> {
        Ok(())
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
    ) -> Result<()> {
        Ok(())
    }
}

/// No agent exists: the steps under test are the interpreter's.
pub struct NoAgents;

#[async_trait]
impl AgentLifecycleService for NoAgents {
    async fn list_agent_versions_by_name(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
        _: &str,
    ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::agent::Agent>> {
        Ok(Vec::new())
    }

    async fn change_agent_status(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
        _: &str,
        _: Option<&str>,
        _: aegis_orchestrator_core::domain::agent::AgentStatus,
    ) -> anyhow::Result<
        aegis_orchestrator_core::domain::repository::StatusChange<
            aegis_orchestrator_core::domain::agent::Agent,
        >,
    > {
        Ok(aegis_orchestrator_core::domain::repository::StatusChange::NotFound)
    }

    async fn deploy_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentManifest,
        _: bool,
        _: aegis_orchestrator_core::domain::agent::AgentScope,
        _: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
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

/// The interpreter's tool invocation service as the daemon wires it for a
/// run's remote tools: dialling the gateway at `url` (its certificate in
/// `ca`), knowing [`SERVER`] as the remote server grounded with `cortex.ground`, so
/// the run's tree server by detection, resolving the
/// person's binding through [`OneBinding`], reading runs from
/// `executions`, gating through `approvals`, and making a run's tree volume
/// on `fsal`'s own storage (`local_host`, as a single node keeps it).
pub fn tool_service(
    url: String,
    ca: &std::path::Path,
    fsal: Arc<AegisFSAL>,
    contexts: Arc<dyn SecurityContextRepository>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    approvals: Arc<ToolApprovalService>,
) -> Arc<ToolInvocationService> {
    tool_service_with(
        url,
        ca,
        fsal,
        contexts,
        executions,
        approvals,
        Arc::new(OneBinding::default()),
    )
}

/// [`tool_service`], resolving credentials and keeping execution tokens
/// through `binding`.
#[allow(clippy::too_many_arguments)]
pub fn tool_service_with(
    url: String,
    ca: &std::path::Path,
    fsal: Arc<AegisFSAL>,
    contexts: Arc<dyn SecurityContextRepository>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    approvals: Arc<ToolApprovalService>,
    binding: Arc<OneBinding>,
) -> Arc<ToolInvocationService> {
    tool_service_at(
        url, ca, fsal, contexts, executions, approvals, binding, None,
    )
}

/// [`tool_service_with`], the run tree server being the Carbon Forge
/// deployment at `origin` when one is given (AEGIS ADR-147 Update
/// `issuer-mint-2026-12-22`): a workload-started run's token is granted at
/// its token endpoint, and its attestation is addressed to it.
#[allow(clippy::too_many_arguments)]
pub fn tool_service_at(
    url: String,
    ca: &std::path::Path,
    fsal: Arc<AegisFSAL>,
    contexts: Arc<dyn SecurityContextRepository>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    approvals: Arc<ToolApprovalService>,
    binding: Arc<OneBinding>,
    origin: Option<String>,
) -> Arc<ToolInvocationService> {
    let url_for_config = url.as_str().into();
    let event_bus = Arc::new(EventBus::new(256));
    let volume_service =
        aegis_orchestrator_core::application::volume_manager::StandardVolumeService::new(
            fsal.volume_repository().clone(),
            fsal.storage_provider().clone(),
            event_bus.clone(),
            "http://localhost:8888".to_string(),
            "local_host",
        )
        .expect("the volume service");
    let user_volumes = Arc::new(
        aegis_orchestrator_core::application::user_volume_service::UserVolumeService::new(
            fsal.volume_repository().clone(),
            Arc::new(volume_service),
            event_bus.clone(),
            aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
        ),
    );
    Arc::new(
        ToolInvocationService::new(
            Arc::new(InMemorySealSessionRepository::new()),
            contexts,
            Arc::new(SealMiddleware::new()),
            Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
            fsal,
            NfsVolumeRegistry::new(),
            Arc::new(NoAgents),
            Arc::new(NoExecutions),
            Arc::new(
                aegis_orchestrator_core::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured(),
            ),
            event_bus,
            Some(url),
        )
        .with_seal_gateway_config(
            Some(&aegis_orchestrator_core::domain::node_config::SealGatewayConfig {
                url: url_for_config,
                ca_cert_path: Some(ca.to_path_buf()),
                remote_servers: [
                    aegis_orchestrator_core::domain::node_config::RemoteServer::grounded_with(
                        SERVER,
                        "cortex.ground",
                    ),
                ]
                .into_iter()
                .collect(),
            }),
            Some(binding),
        )
        .expect("the daemon's seal_gateway wiring accepts the configuration")
        .with_workflow_execution_repo(executions)
        .with_tool_approvals(approvals)
        .with_user_volume_service(user_volumes)
        .with_mint_attestation_issuer(Arc::new(
            aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer::new(
                SEAL_PRIVATE_PEM,
                SEAL_ISSUER,
                &Default::default(),
            )
            .expect("the node's SEAL key"),
        ))
        .with_tree_origin(origin),
    )
}

/// Each call Carbon Forge received: its tool and its arguments.
pub fn calls_of(calls: &Mutex<Vec<InvokeToolRequest>>) -> Vec<(String, Value)> {
    calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c.tool.clone(),
                serde_json::from_str(&c.arguments_json).unwrap_or(Value::Null),
            )
        })
        .collect()
}

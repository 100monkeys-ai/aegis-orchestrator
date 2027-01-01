// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Cortex gRPC Client (ADR-042)
//!
//! Infrastructure-layer client that forwards Cortex gRPC calls from the
//! Orchestrator to the standalone `aegis-cortex` microservice.
//!
//! ## Memoryless Mode
//!
//! If `CORTEX_GRPC_URL` is absent at startup, the Orchestrator never creates
//! a `CortexGrpcClient` and passes `None` throughout. The callers in
//! `AegisRuntimeService` detect `None` and return empty / no-op responses
//! without logging a warning on every call (one `INFO` at startup is enough).
//! A configured Cortex that has not answered yet counts as absent there
//! ([`CortexGrpcClient::has_answered`]; DEC-42 clause 4).
//!
//! ## Connection
//!
//! The connection is made when it is first used, and made again whenever it
//! was lost, so Cortex may start or restart after the Orchestrator.
//! [`CortexGrpcClient::keep_asking`] asks its health check for as long as the
//! process lives, with a growing wait while nothing answers, and holds what it
//! learnt for `/health`.
//!
//! Uses `tonic::transport::Channel` which maintains an internal connection pool.
//! Cloning the client is cheap and is the idiomatic way to obtain a `&mut self`
//! handle for each call while keeping the outer struct `Send + Sync`.
//!
//! ## Authentication
//!
//! When `api_key` is set, every outbound RPC includes an `Authorization: Bearer <key>`
//! metadata header. When absent (self-hosted or dev mode), requests are unauthenticated.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** gRPC proxy to standalone Cortex service
//! - **Related ADRs:** ADR-042 (Separate Cortex Repository)

use crate::application::ports::{CortexPatternPort, StoreTrajectoryPatternCommand};
use crate::infrastructure::tool_router::ToolRouter;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tonic::transport::{Channel, Endpoint};
use tonic::Status;

use crate::infrastructure::aegis_cortex_proto::{
    cortex_service_client::CortexServiceClient, DiscoverAgentsRequest, DiscoverAgentsResponse,
    DiscoverWorkflowsRequest, DiscoverWorkflowsResponse, HealthCheckRequest, IndexAgentRequest,
    IndexAgentResponse, IndexWorkflowRequest, IndexWorkflowResponse, QueryPatternsRequest,
    QueryPatternsResponse, RemoveDiscoveryAgentRequest, RemoveDiscoveryAgentResponse,
    RemoveDiscoveryWorkflowRequest, RemoveDiscoveryWorkflowResponse, StorePatternRequest,
    StorePatternResponse, StoreTrajectoryPatternRequest, StoreTrajectoryPatternResponse,
};

/// How long one connection attempt, and one health check, may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// How long any other call may take. Cortex ends a call itself after 45
/// seconds, so its own answer comes first (zaru ITEM-2428).
const CALL_WITHIN: Duration = Duration::from_secs(60);
/// The wait between two health checks while Cortex answers.
const ASK_EVERY: Duration = Duration::from_secs(30);
/// The first wait once Cortex does not answer; each further one is twice the
/// last, up to [`LONGEST_WAIT`].
const FIRST_WAIT: Duration = Duration::from_secs(1);
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// The wait before the next health check, after `failures` in a row.
fn wait_after(failures: u32) -> Duration {
    match failures {
        0 => ASK_EVERY,
        n => LONGEST_WAIT.min(FIRST_WAIT * 2u32.saturating_pow(n - 1)),
    }
}

/// What the health checks found.
#[derive(Debug, Default)]
struct CortexLink {
    /// The last one was answered.
    answers: watch::Sender<bool>,
    /// Any one was answered since this process started.
    has_answered: AtomicBool,
}

/// Thin wrapper around `CortexServiceClient` that exposes Cortex RPCs.
///
/// `CortexServiceClient<Channel>` is `Clone` — cloning is cheap and re-uses the
/// same underlying HTTP/2 connection pool managed by the `Channel`.
#[derive(Debug, Clone)]
pub struct CortexGrpcClient {
    client: CortexServiceClient<Channel>,
    /// Bearer key for the Cortex service. Prints redacted.
    api_key: Option<crate::domain::secrets::SensitiveString>,
    /// Shared by every clone.
    link: Arc<CortexLink>,
    /// How long a call may take.
    answer_within: Duration,
}

impl CortexGrpcClient {
    /// A client of the standalone Cortex service at `url` (e.g. `http://cortex:50052`).
    /// Nothing is dialled yet, so Cortex need not be up. Called within a Tokio
    /// runtime.
    ///
    /// `api_key` — when `Some`, every RPC will include `Authorization: Bearer <key>`.
    /// Pass `None` for self-hosted or unauthenticated deployments.
    ///
    /// Returns an error if the endpoint URL is malformed.
    pub fn new(url: String, api_key: Option<String>) -> Result<Self, tonic::transport::Error> {
        let channel = Endpoint::from_shared(url)?
            .connect_timeout(ANSWER_WITHIN)
            .connect_lazy();
        Ok(Self {
            client: CortexServiceClient::new(channel),
            api_key: api_key.map(crate::domain::secrets::SensitiveString::new),
            link: Arc::default(),
            answer_within: CALL_WITHIN,
        })
    }

    /// Whether Cortex answered the last health check.
    pub fn answers(&self) -> bool {
        *self.link.answers.borrow()
    }

    /// Wait until Cortex answers; at once if it does.
    pub async fn wait_until_it_answers(&self) {
        let mut link = self.link.answers.subscribe();
        // The sender lives as long as `self`, so the wait cannot fail.
        let _ = link.wait_for(|answers| *answers).await;
    }

    /// Whether Cortex has answered since this process started. Until it has,
    /// the Orchestrator is in memoryless mode (DEC-42 clause 4).
    pub fn has_answered(&self) -> bool {
        self.link.has_answered.load(Ordering::Relaxed)
    }

    /// Keep what an ask learnt, and serve it as this node's own metric: 1 when
    /// Cortex answered, 0 when not.
    fn record(&self, answers: bool) {
        metrics::gauge!("aegis_cortex_answers").set(if answers { 1.0 } else { 0.0 });
        if answers {
            self.link.has_answered.store(true, Ordering::Relaxed);
        }
        self.link.answers.send_replace(answers);
    }

    /// Ask Cortex's health check once, which needs no key, and record whether
    /// it answered. What it says of its own stores is not read.
    pub async fn ask(&self) -> bool {
        let mut client = self.client.clone();
        let request = self.authed_request(HealthCheckRequest::default());
        let asked = tokio::time::timeout(ANSWER_WITHIN, client.health_check(request)).await;
        let answers = matches!(asked, Ok(Ok(_)));
        self.record(answers);
        answers
    }

    /// Ask for as long as the process lives: every `ASK_EVERY` while Cortex
    /// answers, after `wait_after` while it does not (zaru ITEM-1899). Each
    /// change is logged once.
    pub fn keep_asking(&self) {
        let client = self.clone();
        tokio::spawn(async move {
            let mut failures = 0u32;
            loop {
                let answered_before = client.answers();
                if client.ask().await {
                    if !answered_before {
                        tracing::info!("Cortex answers: memory and search are available");
                    }
                    failures = 0;
                } else {
                    if answered_before {
                        tracing::warn!("Cortex stopped answering; asking again");
                    } else if failures == 0 {
                        tracing::info!(
                            "Cortex does not answer: Orchestrator running in memoryless mode until it does"
                        );
                    }
                    failures = failures.saturating_add(1);
                }
                tokio::time::sleep(wait_after(failures)).await;
            }
        });
    }

    /// Wrap a request body in a `tonic::Request`, injecting the `Authorization`
    /// header when an API key is configured.
    fn authed_request<T>(&self, body: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(body);
        if let Some(ref key) = self.api_key {
            // Read to send as the bearer header.
            if let Ok(val) =
                tonic::metadata::MetadataValue::try_from(format!("Bearer {}", key.expose()))
            {
                req.metadata_mut().insert("authorization", val);
            }
        }
        req
    }

    /// What `call` answers, or `DEADLINE_EXCEEDED` when Cortex does not answer
    /// in time.
    async fn answer<T>(
        &self,
        call: impl std::future::Future<Output = Result<tonic::Response<T>, Status>>,
    ) -> Result<T, Status> {
        match tokio::time::timeout(self.answer_within, call).await {
            Ok(answer) => Ok(answer?.into_inner()),
            Err(_) => Err(Status::deadline_exceeded("Cortex did not answer in time")),
        }
    }

    /// Forward a `QueryPatterns` RPC to the Cortex service.
    pub async fn query_patterns(
        &self,
        request: QueryPatternsRequest,
    ) -> Result<QueryPatternsResponse, Status> {
        let mut client = self.client.clone();
        let call = client.query_patterns(self.authed_request(request));
        self.answer(call).await
    }

    /// Forward a `StorePattern` RPC to the Cortex service.
    pub async fn store_pattern(
        &self,
        request: StorePatternRequest,
    ) -> Result<StorePatternResponse, Status> {
        let mut client = self.client.clone();
        let call = client.store_pattern(self.authed_request(request));
        self.answer(call).await
    }

    /// Forward a `StoreTrajectoryPattern` RPC to the Cortex service (ADR-049).
    pub async fn store_trajectory_pattern(
        &self,
        request: StoreTrajectoryPatternRequest,
    ) -> Result<StoreTrajectoryPatternResponse, Status> {
        let mut client = self.client.clone();
        let call = client.store_trajectory_pattern(self.authed_request(request));
        self.answer(call).await
    }

    /// Index (upsert) an agent in the Cortex discovery index.
    pub async fn index_agent(
        &self,
        request: IndexAgentRequest,
    ) -> Result<IndexAgentResponse, Status> {
        let mut client = self.client.clone();
        let call = client.index_agent(self.authed_request(request));
        self.answer(call).await
    }

    /// Index (upsert) a workflow in the Cortex discovery index.
    pub async fn index_workflow(
        &self,
        request: IndexWorkflowRequest,
    ) -> Result<IndexWorkflowResponse, Status> {
        let mut client = self.client.clone();
        let call = client.index_workflow(self.authed_request(request));
        self.answer(call).await
    }

    /// Remove an agent from the Cortex discovery index.
    pub async fn remove_discovery_agent(
        &self,
        request: RemoveDiscoveryAgentRequest,
    ) -> Result<RemoveDiscoveryAgentResponse, Status> {
        let mut client = self.client.clone();
        let call = client.remove_agent(self.authed_request(request));
        self.answer(call).await
    }

    /// Remove a workflow from the Cortex discovery index.
    pub async fn remove_discovery_workflow(
        &self,
        request: RemoveDiscoveryWorkflowRequest,
    ) -> Result<RemoveDiscoveryWorkflowResponse, Status> {
        let mut client = self.client.clone();
        let call = client.remove_workflow(self.authed_request(request));
        self.answer(call).await
    }

    /// Search for agents in the Cortex discovery index.
    pub async fn discover_agents(
        &self,
        request: DiscoverAgentsRequest,
    ) -> Result<DiscoverAgentsResponse, Status> {
        let mut client = self.client.clone();
        let call = client.discover_agents(self.authed_request(request));
        self.answer(call).await
    }

    /// Search for workflows in the Cortex discovery index.
    pub async fn discover_workflows(
        &self,
        request: DiscoverWorkflowsRequest,
    ) -> Result<DiscoverWorkflowsResponse, Status> {
        let mut client = self.client.clone();
        let call = client.discover_workflows(self.authed_request(request));
        self.answer(call).await
    }
}

/// Reduce a tool-argument JSON blob to a content-free *shape* signature
/// before forwarding it to the Cortex learning service.
///
/// Audit 002 §4.37.3 — Cortex stores **process data**, not customer content.
/// The orchestrator was forwarding the full `arguments_json` payload, which
/// for tools like `web_fetch`, `mcp.send_email`, `db.query`, etc. carries
/// the raw user data in the call. Cortex only needs the structural
/// trajectory (which declared keys were present, which types) to learn
/// tool-call patterns; the leaf values are never required and must not leave
/// the orchestrator boundary.
///
/// Strategy: parse the JSON; of an object, retain the keys that `schema`, the
/// tool's own input schema, declares, and replace each value with a JSON-type
/// tag (`"<string>"`, `"<number>"`, `"<bool>"`, `"<null>"`, `"<array:N>"`,
/// `"<object>"`). A key the schema does not declare is the caller's text and
/// is dropped; an object whose keys no schema declares becomes `"<object>"`.
/// On parse failure, drop the payload entirely with a fixed `"<unparseable>"`
/// marker so we never accidentally exfiltrate a malformed-but-leaky string.
fn redact_arguments_for_cortex(
    schema: Option<&serde_json::Value>,
    arguments_json: &str,
) -> String {
    let value: serde_json::Value = match serde_json::from_str(arguments_json) {
        Ok(v) => v,
        Err(_) => return "\"<unparseable>\"".to_string(),
    };
    serde_json::to_string(&redact_value(schema, &value))
        .unwrap_or_else(|_| "\"<error>\"".to_string())
}

fn redact_value(
    schema: Option<&serde_json::Value>,
    value: &serde_json::Value,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let declared = schema
                .and_then(|schema| schema.get("properties"))
                .and_then(serde_json::Value::as_object);
            let Some(declared) = declared else {
                return serde_json::Value::String("<object>".to_string());
            };
            let redacted: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .filter_map(|(k, v)| {
                    let schema = declared.get(k)?;
                    Some((k.clone(), redact_value(Some(schema), v)))
                })
                .collect();
            serde_json::Value::Object(redacted)
        }
        serde_json::Value::Array(items) => {
            // Preserve length (useful structural signal for trajectory
            // matching) but drop every element value.
            serde_json::Value::String(format!("<array:{}>", items.len()))
        }
        serde_json::Value::String(_) => serde_json::Value::String("<string>".to_string()),
        serde_json::Value::Number(_) => serde_json::Value::String("<number>".to_string()),
        serde_json::Value::Bool(_) => serde_json::Value::String("<bool>".to_string()),
        serde_json::Value::Null => serde_json::Value::String("<null>".to_string()),
    }
}

#[async_trait]
impl CortexPatternPort for CortexGrpcClient {
    async fn store_trajectory_pattern(
        &self,
        request: StoreTrajectoryPatternCommand,
    ) -> anyhow::Result<()> {
        if !self.has_answered() {
            tracing::debug!("Trajectory pattern not stored: memoryless mode");
            return Ok(());
        }
        let proto_request = StoreTrajectoryPatternRequest {
            task_signature: request.task_signature,
            steps: request
                .steps
                .into_iter()
                .map(
                    |s| crate::infrastructure::aegis_cortex_proto::TrajectoryStep {
                        // Audit 002 §4.37.3: redact customer content from
                        // the payload before crossing the orchestrator
                        // boundary. Cortex receives the structural shape
                        // only.
                        arguments_json: redact_arguments_for_cortex(
                            ToolRouter::builtin_input_schema(&s.tool_name).as_ref(),
                            &s.arguments_json,
                        ),
                        tool_name: s.tool_name,
                        order_index: s.order_index,
                    },
                )
                .collect(),
            success_score: request.success_score,
            // Cortex partitions trajectories by tenant.
            tenant_id: request.tenant_id,
        };

        CortexGrpcClient::store_trajectory_pattern(self, proto_request)
            .await
            .map(|_| tracing::info!("Successfully stored TrajectoryPattern in Cortex"))
            .map_err(|e| anyhow::anyhow!(e.to_string()))
    }
}

#[cfg(test)]
mod cortex_redaction_tests {
    use super::*;

    #[tokio::test]
    async fn cortex_client_debug_does_not_print_the_api_key() {
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let client = CortexGrpcClient {
            client: CortexServiceClient::new(channel),
            api_key: Some("Mk7-cortex-api-key-marker".into()),
            link: Default::default(),
            answer_within: CALL_WITHIN,
        };
        let printed = format!("{client:?}");
        assert!(
            !printed.contains("Mk7-cortex-api-key-marker"),
            "CortexGrpcClient's Debug printed its API key: {printed}"
        );
    }

    /// A tool's input schema that declares `names`, each as `schema`.
    fn declaring(names: &[&str], schema: serde_json::Value) -> serde_json::Value {
        let properties: serde_json::Map<String, serde_json::Value> = names
            .iter()
            .map(|name| (name.to_string(), schema.clone()))
            .collect();
        serde_json::json!({"type": "object", "properties": properties})
    }

    /// Audit 002 §4.37.3 regression — leaf values of every JSON type must
    /// be replaced with a type tag so customer content cannot egress to
    /// Cortex through `arguments_json`.
    #[test]
    fn redact_strips_string_number_bool_null_leaves() {
        let input = r#"{
            "url": "https://victim.example.com/secret?api_key=AKIA1234",
            "retries": 3,
            "force": true,
            "context": null
        }"#;
        let schema = declaring(&["url", "retries", "force", "context"], true.into());
        let out = redact_arguments_for_cortex(Some(&schema), input);
        assert!(!out.contains("victim.example.com"));
        assert!(!out.contains("AKIA1234"));
        assert!(!out.contains('3'));
        assert!(out.contains("<string>"));
        assert!(out.contains("<number>"));
        assert!(out.contains("<bool>"));
        assert!(out.contains("<null>"));
        // The keys the schema declares are preserved: they're tool-schema
        // fields, not customer content.
        assert!(out.contains("\"url\""));
        assert!(out.contains("\"retries\""));
    }

    #[test]
    fn redact_collapses_arrays_to_length_signal() {
        let input = r#"{"to": ["alice@example.com", "bob@example.com", "eve@example.com"]}"#;
        let schema = declaring(&["to"], true.into());
        let out = redact_arguments_for_cortex(Some(&schema), input);
        assert!(!out.contains("alice"));
        assert!(!out.contains("eve"));
        assert!(out.contains("<array:3>"));
    }

    #[test]
    fn redact_recurses_into_nested_objects() {
        let input = r#"{"outer": {"inner_secret": "DROP TABLE users", "undeclared": 1}}"#;
        let schema = declaring(&["outer"], declaring(&["inner_secret"], true.into()));
        let out = redact_arguments_for_cortex(Some(&schema), input);
        assert_eq!(out, r#"{"outer":{"inner_secret":"<string>"}}"#);
    }

    #[test]
    fn redact_unparseable_input_is_dropped_entirely() {
        let out = redact_arguments_for_cortex(None, "not json at all { secret_value");
        assert_eq!(out, "\"<unparseable>\"");
    }
}

#[cfg(test)]
pub(crate) mod cortex_bearer_tests {
    use super::*;
    use crate::infrastructure::aegis_cortex_proto::{
        ApplyCortisolRequest, ApplyCortisolResponse, ApplyDopamineRequest, ApplyDopamineResponse,
        CreateEdgeRequest, CreateEdgeResponse, CreateNodeRequest, CreateNodeResponse,
        DiscoverAgentsRequest, DiscoverAgentsResponse, DiscoverWorkflowsRequest,
        DiscoverWorkflowsResponse, GetMetricsRequest, GetMetricsResponse, GetPatternRequest,
        GetPatternResponse, GetSkillRequest, GetSkillResponse, HealthCheckRequest,
        HealthCheckResponse, IndexAgentRequest, IndexAgentResponse, IndexWorkflowRequest,
        IndexWorkflowResponse, ListSkillsRequest, ListSkillsResponse, QueryGraphRequest,
        QueryGraphResponse, QueryPatternsRequest, QueryPatternsResponse,
        RemoveDiscoveryAgentRequest, RemoveDiscoveryAgentResponse, RemoveDiscoveryWorkflowRequest,
        RemoveDiscoveryWorkflowResponse, StorePatternRequest, StorePatternResponse,
        StoreTrajectoryPatternRequest, StoreTrajectoryPatternResponse, TraverseGraphRequest,
        TraverseGraphResponse, TriggerConsolidationRequest, TriggerConsolidationResponse,
        TriggerPruningRequest, TriggerPruningResponse, UpdatePatternSuccessRequest,
        UpdatePatternSuccessResponse,
    };

    /// A stand-in Cortex service on a loopback port: records the
    /// `authorization` metadata of a QueryPatterns call, and what each
    /// QueryPatterns and StorePattern call asked.
    #[derive(Clone, Default)]
    pub(crate) struct RecordingCortex {
        /// Take a QueryPatterns call and never answer it.
        silent: bool,
        seen: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        pub(crate) queried: std::sync::Arc<std::sync::Mutex<Vec<QueryPatternsRequest>>>,
        pub(crate) stored: std::sync::Arc<std::sync::Mutex<Vec<StorePatternRequest>>>,
        trajectories: std::sync::Arc<std::sync::Mutex<Vec<StoreTrajectoryPatternRequest>>>,
    }

    #[tonic::async_trait]
    impl crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexService
        for RecordingCortex
    {
        async fn query_patterns(
            &self,
            request: tonic::Request<QueryPatternsRequest>,
        ) -> Result<tonic::Response<QueryPatternsResponse>, tonic::Status> {
            *self.seen.lock().unwrap() = request
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            self.queried.lock().unwrap().push(request.into_inner());
            if self.silent {
                std::future::pending::<()>().await;
            }
            Ok(tonic::Response::new(QueryPatternsResponse::default()))
        }
        async fn store_pattern(
            &self,
            request: tonic::Request<StorePatternRequest>,
        ) -> Result<tonic::Response<StorePatternResponse>, tonic::Status> {
            self.stored.lock().unwrap().push(request.into_inner());
            Ok(tonic::Response::new(StorePatternResponse {
                pattern_id: "pattern-1".to_string(),
                ..Default::default()
            }))
        }
        /// Records a trajectory, and the tenant it is stored as.
        async fn store_trajectory_pattern(
            &self,
            request: tonic::Request<StoreTrajectoryPatternRequest>,
        ) -> Result<tonic::Response<StoreTrajectoryPatternResponse>, tonic::Status> {
            *self.seen.lock().unwrap() = Some(request.get_ref().tenant_id.clone());
            self.trajectories.lock().unwrap().push(request.into_inner());
            Ok(tonic::Response::new(
                StoreTrajectoryPatternResponse::default(),
            ))
        }
        async fn get_pattern(
            &self,
            _: tonic::Request<GetPatternRequest>,
        ) -> Result<tonic::Response<GetPatternResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn apply_dopamine(
            &self,
            _: tonic::Request<ApplyDopamineRequest>,
        ) -> Result<tonic::Response<ApplyDopamineResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn apply_cortisol(
            &self,
            _: tonic::Request<ApplyCortisolRequest>,
        ) -> Result<tonic::Response<ApplyCortisolResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn update_pattern_success(
            &self,
            _: tonic::Request<UpdatePatternSuccessRequest>,
        ) -> Result<tonic::Response<UpdatePatternSuccessResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn create_node(
            &self,
            _: tonic::Request<CreateNodeRequest>,
        ) -> Result<tonic::Response<CreateNodeResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn create_edge(
            &self,
            _: tonic::Request<CreateEdgeRequest>,
        ) -> Result<tonic::Response<CreateEdgeResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn traverse_graph(
            &self,
            _: tonic::Request<TraverseGraphRequest>,
        ) -> Result<tonic::Response<TraverseGraphResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn query_graph(
            &self,
            _: tonic::Request<QueryGraphRequest>,
        ) -> Result<tonic::Response<QueryGraphResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn list_skills(
            &self,
            _: tonic::Request<ListSkillsRequest>,
        ) -> Result<tonic::Response<ListSkillsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_skill(
            &self,
            _: tonic::Request<GetSkillRequest>,
        ) -> Result<tonic::Response<GetSkillResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn index_agent(
            &self,
            _: tonic::Request<IndexAgentRequest>,
        ) -> Result<tonic::Response<IndexAgentResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn index_workflow(
            &self,
            _: tonic::Request<IndexWorkflowRequest>,
        ) -> Result<tonic::Response<IndexWorkflowResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn remove_agent(
            &self,
            _: tonic::Request<RemoveDiscoveryAgentRequest>,
        ) -> Result<tonic::Response<RemoveDiscoveryAgentResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn remove_workflow(
            &self,
            _: tonic::Request<RemoveDiscoveryWorkflowRequest>,
        ) -> Result<tonic::Response<RemoveDiscoveryWorkflowResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn discover_agents(
            &self,
            _: tonic::Request<DiscoverAgentsRequest>,
        ) -> Result<tonic::Response<DiscoverAgentsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn discover_workflows(
            &self,
            _: tonic::Request<DiscoverWorkflowsRequest>,
        ) -> Result<tonic::Response<DiscoverWorkflowsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn trigger_consolidation(
            &self,
            _: tonic::Request<TriggerConsolidationRequest>,
        ) -> Result<tonic::Response<TriggerConsolidationResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn trigger_pruning(
            &self,
            _: tonic::Request<TriggerPruningRequest>,
        ) -> Result<tonic::Response<TriggerPruningResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn remove_tenant(
            &self,
            _: tonic::Request<crate::infrastructure::aegis_cortex_proto::RemoveTenantRequest>,
        ) -> Result<
            tonic::Response<crate::infrastructure::aegis_cortex_proto::RemoveTenantResponse>,
            tonic::Status,
        > {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn get_metrics(
            &self,
            _: tonic::Request<GetMetricsRequest>,
        ) -> Result<tonic::Response<GetMetricsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("not used by this test"))
        }
        async fn health_check(
            &self,
            _: tonic::Request<HealthCheckRequest>,
        ) -> Result<tonic::Response<HealthCheckResponse>, tonic::Status> {
            Ok(tonic::Response::new(HealthCheckResponse::default()))
        }
    }

    /// zaru ITEM-1899: a core started while Cortex was down did without
    /// memory and search until its own next start.
    #[tokio::test]
    async fn a_client_made_while_cortex_is_down_reaches_it_once_it_is_up() {
        use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let client =
            CortexGrpcClient::new(format!("http://{addr}"), None).expect("a well-formed address");

        assert!(!client.ask().await, "nothing listens, yet Cortex answered");
        assert!(!client.answers());
        assert!(!client.has_answered());

        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let service = RecordingCortex::default();
            let _ = tonic::transport::Server::builder()
                .add_service(CortexServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
        });

        assert!(client.ask().await, "Cortex is up, yet it was not reached");
        assert!(client.answers());
        assert!(client.has_answered());
        client
            .query_patterns(QueryPatternsRequest::default())
            .await
            .expect("the same client serves calls");
    }

    /// zaru ITEM-2428: a call that Cortex takes and does not answer ends.
    #[tokio::test]
    async fn a_call_cortex_never_answers_ends_at_the_limit() {
        use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = RecordingCortex {
            silent: true,
            ..Default::default()
        };
        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let _ = tonic::transport::Server::builder()
                .add_service(CortexServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
        });
        let mut client =
            CortexGrpcClient::new(format!("http://{addr}"), None).expect("a well-formed address");
        client.answer_within = Duration::from_millis(200);

        let call = client.query_patterns(QueryPatternsRequest::default());
        let answer = tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .expect("the call ends at the limit");

        let status = answer.expect_err("Cortex never answered");
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded, "{status}");
    }

    #[tokio::test]
    async fn a_cortex_that_is_lost_has_still_answered_once() {
        let client = CortexGrpcClient::new("http://127.0.0.1:1".to_string(), None)
            .expect("a well-formed address");
        client.record(true);
        client.record(false);
        assert!(!client.answers());
        assert!(client.has_answered());
    }

    /// zaru ITEM-2030: three servers were cut off from a healthy Cortex for a
    /// day, and only `/health` could have said so. A node that never asked
    /// Cortex serves no value, so nothing rings for one that has none.
    #[tokio::test]
    async fn each_ask_reports_whether_this_node_reaches_cortex() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let client = CortexGrpcClient::new("http://127.0.0.1:1".to_string(), None)
            .expect("a well-formed address");
        assert!(
            !handle.render().contains("aegis_cortex_answers"),
            "a value before the first ask"
        );

        assert!(!client.ask().await);
        let scrape = handle.render();
        assert!(scrape.contains("aegis_cortex_answers 0"), "{scrape}");

        client.record(true);
        let scrape = handle.render();
        assert!(scrape.contains("aegis_cortex_answers 1"), "{scrape}");
    }

    #[test]
    fn the_wait_grows_to_a_minute_and_starts_over_after_an_answer() {
        let waits = [1, 2, 3, 4, 5, 6, 7, 8, 1000].map(|n| wait_after(n).as_secs());
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(wait_after(0), ASK_EVERY);
    }

    /// A trajectory is sent with the tenant its command names. (The command is
    /// read from JSON so that this test names the tenant whatever fields the
    /// command has.)
    #[tokio::test]
    async fn a_trajectory_is_sent_as_its_tenants() {
        use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = RecordingCortex {
            seen: seen.clone(),
            ..Default::default()
        };
        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let _ = tonic::transport::Server::builder()
                .add_service(CortexServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
        });
        let client =
            CortexGrpcClient::new(format!("http://{addr}"), None).expect("a well-formed address");
        // Nothing is stored before Cortex has answered (memoryless mode).
        assert!(client.ask().await, "the stand-in service did not answer");
        let command: StoreTrajectoryPatternCommand = serde_json::from_value(serde_json::json!({
            "task_signature": "task: write a file",
            "steps": [{"tool_name": "write_file", "arguments_json": "{}", "order_index": 0}],
            "success_score": 0.9,
            "tenant_id": "tenant-a",
        }))
        .expect("a trajectory command");

        CortexPatternPort::store_trajectory_pattern(&client, command)
            .await
            .expect("served");

        assert_eq!(
            seen.lock().unwrap().clone().as_deref(),
            Some("tenant-a"),
            "the trajectory does not name its tenant"
        );
    }

    /// A step keeps the argument names that a built-in tool's own schema
    /// declares, and of anything else only its kind.
    #[tokio::test]
    async fn a_trajectory_keeps_the_argument_names_of_the_tools_schema() {
        use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = RecordingCortex::default();
        let trajectories = service.trajectories.clone();
        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let _ = tonic::transport::Server::builder()
                .add_service(CortexServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
        });
        let client =
            CortexGrpcClient::new(format!("http://{addr}"), None).expect("a well-formed address");
        assert!(client.ask().await, "the stand-in service did not answer");
        let built_in = serde_json::json!({
            "command": "sh",
            "args": ["-c", "true"],
            "env_additions": {"QUILLON": "v"},
            "undeclared": {"inner": 1},
        });
        let other = serde_json::json!({"field": {"inner": "v"}});
        let command: StoreTrajectoryPatternCommand = serde_json::from_value(serde_json::json!({
            "task_signature": "file write",
            "steps": [
                {"tool_name": "cmd.run", "arguments_json": built_in.to_string(), "order_index": 0},
                {"tool_name": "example.tool", "arguments_json": other.to_string(), "order_index": 1},
            ],
            "success_score": 0.9,
            "tenant_id": "tenant-a",
        }))
        .expect("a trajectory command");

        CortexPatternPort::store_trajectory_pattern(&client, command)
            .await
            .expect("served");

        let stored = trajectories.lock().unwrap();
        let kept: Vec<serde_json::Value> = stored[0]
            .steps
            .iter()
            .map(|step| serde_json::from_str(&step.arguments_json).unwrap())
            .collect();
        let of_the_schema = serde_json::json!({
            "command": "<string>",
            "args": "<array:2>",
            "env_additions": "<object>",
        });
        assert_eq!(kept, [of_the_schema, serde_json::json!("<object>")]);
    }

    /// The `authorization` value a call of a client given `api_key` carries.
    async fn authorization_sent(api_key: Option<String>) -> Option<String> {
        use crate::infrastructure::aegis_cortex_proto::cortex_service_server::CortexServiceServer;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = RecordingCortex {
            seen: seen.clone(),
            ..Default::default()
        };
        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let _ = tonic::transport::Server::builder()
                .add_service(CortexServiceServer::new(service))
                .serve_with_incoming(incoming)
                .await;
        });
        let client = CortexGrpcClient::new(format!("http://{addr}"), api_key)
            .expect("a well-formed address");

        client
            .query_patterns(QueryPatternsRequest::default())
            .await
            .expect("served");

        let sent = seen.lock().unwrap().clone();
        sent
    }

    /// A call from the Cortex client carries the API key, exactly as
    /// configured, as its bearer token.
    #[tokio::test]
    async fn cortex_client_sends_the_api_key_as_configured() {
        let sent = authorization_sent(Some("Mk7-cortex-bearer-marker".to_string())).await;
        assert_eq!(
            sent.as_deref(),
            Some("Bearer Mk7-cortex-bearer-marker"),
            "the Cortex client presented a different bearer token than the key configured"
        );
    }

    /// `spec.cortex.api_key` as the daemon resolves it at startup: a literal,
    /// `env:NAME` or `secret:<engine>/<path>#<field>` (ADR-086). The client
    /// presents the value the reference names, never the reference.
    #[tokio::test]
    async fn the_configured_reference_is_resolved_before_it_is_sent() {
        use crate::domain::secrets::{AccessContext, SecretStore, SensitiveString};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

        let store = std::sync::Arc::new(TestSecretStore::new());
        store
            .write(
                "kv",
                "cortex/api-key",
                std::collections::HashMap::from([(
                    "value".to_string(),
                    SensitiveString::new("Mk7-from-the-store"),
                )]),
            )
            .await
            .expect("stored");
        let secrets = SecretsManager::from_store(
            store,
            std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        );
        std::env::set_var("AEGIS_TEST_CORTEX_KEY_ITEM_131", "Mk7-from-the-variable");

        for (configured, key) in [
            ("Mk7-literal", "Mk7-literal"),
            (
                "env:AEGIS_TEST_CORTEX_KEY_ITEM_131",
                "Mk7-from-the-variable",
            ),
            ("secret:kv/cortex/api-key#value", "Mk7-from-the-store"),
            ("secret:kv/cortex/api-key", "Mk7-from-the-store"),
        ] {
            let resolved = secrets
                .resolve_config_value(configured, &AccessContext::system("test"))
                .await
                .unwrap_or_else(|e| panic!("{configured} did not resolve: {e}"));
            assert_eq!(
                authorization_sent(Some(resolved.expose().to_string())).await,
                Some(format!("Bearer {key}")),
                "configured as {configured}"
            );
        }
        std::env::remove_var("AEGIS_TEST_CORTEX_KEY_ITEM_131");
    }

    /// A reference to nothing is an error, never a key.
    #[tokio::test]
    async fn a_reference_that_names_nothing_is_an_error() {
        use crate::domain::secrets::AccessContext;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

        let secrets = SecretsManager::from_store(
            std::sync::Arc::new(TestSecretStore::new()),
            std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        );
        for configured in [
            "env:AEGIS_TEST_CORTEX_KEY_NEVER_SET",
            "secret:kv/cortex/absent#value",
            "secret:no-engine",
        ] {
            let resolved = secrets
                .resolve_config_value(configured, &AccessContext::system("test"))
                .await;
            assert!(resolved.is_err(), "{configured} resolved to a value");
        }
    }
}

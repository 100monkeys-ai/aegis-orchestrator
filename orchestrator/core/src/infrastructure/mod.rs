// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Infrastructure Layer (`aegis-core`)
//!
//! Implements the interfaces declared in `crate::domain` and `crate::application`
//! using real I/O: databases, container runtimes, NFS, LLM APIs, and event streaming.
//!
//! ## Module Map
//!
//! | Module | Contents | Key ADR |
//! |--------|----------|---------|
//! | [`repositories`] | `AgentRepository`, `ExecutionRepository`, `VolumeRepository` impls | ADR-025 |
//! | [`runtime`] | Docker runtime adapter implementing `AgentRuntime` trait | ADR-027 |
//! | [`image_manager`] | `DockerImageManager` trait + `StandardDockerImageManager`, `CredentialResolver` | ADR-045 |
//! | [`nfs`] | NFS Server Gateway: `AegisFSAL`, `NfsServer`, `AegisFileHandle` | ADR-036 |
//! | [`fuse`] | FUSE FSAL Transport: `FuseFsalDaemon`, bind-mount volume access | ADR-107 |
//! | [`seal`] | SEAL: attestation, envelope, middleware, policy engine, signature | ADR-035 |
//! | [`event_bus`] | In-memory pub/sub `EventBus` + `DomainEvent` unified enum | ADR-030 |
//! | [`llm`] | LLM provider adapters (OpenAI, Anthropic, Ollama) anti-corruption layer | ADR-009 |
//! | [`storage`] | `SeaweedFSAdapter` implementing `StorageProvider` | ADR-032 |
//! | [`security_context`] | `InMemorySecurityContextRepository` | ADR-035 |
//! | [`tool_router`] | `ToolRouter` MCP proxy + `InMemorySealSessionRepository` | ADR-033 |
//! | [`secrets_manager`] | `OpenBaoSecretStore`, `SecretsManager`, `MockSecretStore` | ADR-034 |
//! | [`db`] | SQLx PostgreSQL connection pool | ADR-025 |
//! | [`workflow_parser`] | YAML → `Workflow` aggregate deserializer | ADR-015/031 |
//! | [`agent_manifest_parser`] | YAML → `AgentManifest` deserializer | — |
//! | [`prompt_template_engine`] | Handlebars template expansion for agent prompts | ADR-031 |
//! | [`context_loader`] | Loads `spec.context` items into agent prompts | — |
//! | [`temporal_client`] | Temporal.io workflow client (deferred) | ADR-022 |

//! | [`aegis_runtime_proto`] | Generated `aegis.runtime.v1` types shared by server | ADR-042 |
//! | [`aegis_cortex_proto`] | Generated `aegis.cortex.v1` types for Cortex service | ADR-042 |
//! | [`seal_gateway_proto`] | Generated `aegis.seal_gateway.v1` gRPC types | ADR-053 |
//! | [`cortex_client`] | `CortexGrpcClient` — forwards Cortex RPCs to standalone `aegis-cortex` | ADR-042 |
//! | [`sensor`] | `SensorService` + `StdinSensor` — always-on stimulus listeners (ADR-021) |
//! | [`iam`] | `StandardIamService` — JWKS-based JWT validation | ADR-041 |

pub mod account_closing;
pub mod admin_audit;
pub mod aegis_cluster_proto;
pub mod aegis_cortex_proto;
pub mod aegis_edge_run_proto;
pub mod aegis_node_config_proto;
pub mod aegis_remote_storage_proto;
pub mod aegis_runtime_proto;
pub mod agent_manifest_parser;
pub mod calendar;
pub mod cluster;
pub mod container_step_runner;
pub mod context_loader;
pub mod cortex_client;
pub mod db;
pub mod discovery;
pub mod docker;
pub mod edge;
pub mod event_bus;
pub mod fuse;
#[cfg(target_os = "linux")]
pub(crate) mod host_metrics;
pub mod iam;
pub mod image_build;
pub mod image_manager;
pub mod llm;
pub mod log_sanitizer;
pub mod mail;
pub(crate) mod manifest_refusal;
pub mod network_layer;
pub mod nfs;
pub(crate) mod path_room;
pub mod platform_tls;
pub mod prompt_template_engine;
pub mod rate_limit;
pub mod repositories;
pub mod runtime;
pub mod seal;
pub mod seal_gateway_proto;
pub mod secret_store_watch;
pub mod secret_submission;
pub mod secrets_manager;
pub mod security_context;
pub mod sensor;
pub mod server_timing;
pub mod step_disk;
pub mod step_file_store;
pub(crate) mod step_meter;
pub(crate) mod step_volumes;
pub mod storage;
pub mod telemetry;
pub mod template_rendering;
pub mod temporal_client;
pub mod temporal_connection;
#[cfg(test)]
mod temporal_connection_tests;
pub mod temporal_event_listener;
pub mod temporal_proto;
pub mod tenant_erasure;
#[cfg(test)]
pub(crate) mod test_podman;
pub mod tool_router;
pub mod unix_socket;
pub mod web_tools;
pub mod workflow_parser;
pub mod workload_identity_jwks;

pub use cortex_client::CortexGrpcClient;
pub use temporal_event_listener::{
    TemporalEventListener, TemporalEventMapper, TemporalEventPayload,
};

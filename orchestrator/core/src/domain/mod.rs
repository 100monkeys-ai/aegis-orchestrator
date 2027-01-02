// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Domain Layer
//!
//! Pure business logic for AEGIS. This module contains all aggregates, value objects,
//! domain services, and repository *traits* (interfaces). It has **no I/O dependencies**
//! — no database calls, no HTTP, no filesystem access. Infrastructure implementations
//! live in [`crate::infrastructure`].
//!
//! ## Module Map
//!
//! | Module | Bounded Context | Description |
//! |---|---|---|
//! | [`agent`] | BC-1 Agent Lifecycle | `Agent` aggregate, `AgentManifest`, `AgentId` |
//! | [`execution`] | BC-2 Execution | `Execution` aggregate, `Iteration`, 100monkeys loop types |
//! | [`supervisor`] | BC-2 Execution | `Supervisor` domain service driving the iteration loop (ADR-005) |
//! | [`runtime`] | BC-2 Execution | `AgentRuntime` trait, `RuntimeConfig`, `InstanceId` |
//! | [`runtime_registry`] | BC-2 Execution | `StandardRuntimeRegistry` — certified language+version → image mapping (ADR-043) |
//! | [`policy`] | BC-4 Security Policy | `SecurityPolicy`, `NetworkPolicy`, `FilesystemPolicy`, `ResourceLimits` |
//! | [`security_context`] | BC-4/BC-12 SEAL | `SecurityContext` aggregate, `Capability` value object |
//! | [`seal_session`] | BC-12 SEAL | `SealSession` aggregate, `EnvelopeVerifier` trait |
//! | [`seal_session_repository`] | BC-12 SEAL | `SealSessionRepository` trait |
//! | [`workflow`] | BC-3 Workflow | `Workflow` FSM aggregate, `WorkflowState`, `Blackboard` (ADR-015) |
//! | [`workflow_registry`] | BC-8 Stimulus-Response | `WorkflowRegistry` aggregate root — routing table + RouterAgent ref (ADR-021) |
//! | [`stimulus`] | BC-8 Stimulus-Response | `Stimulus`, `StimulusId`, `StimulusSource`, `RoutingDecision` value objects (ADR-021) |
//! | [`volume`] | BC-7 Storage Gateway | `Volume` aggregate, `StorageClass`, `VolumeMount` (ADR-032) |
//! | [`storage`] | BC-7 Storage Gateway | `StorageProvider` trait, `OpenMode`, ACL for SeaweedFS |
//! | [`fsal`] | BC-7 Storage Gateway | `AegisFSAL` transport-agnostic security boundary (ADR-036) |
//! | [`path_sanitizer`] | BC-7 Storage Gateway | Path canonicalization and traversal-rejection |
//! | [`mcp`] | BC-12 SEAL / Tool Routing | `MCPError`, `ToolInputContract`, MCP integration types (ADR-033) |
//! | [`secrets`] | BC-11 Secrets & Identity | `SensitiveString`, `SecretPath`, `AccessContext`, `DomainDynamicSecret` (ADR-034) |
//! | [`shared_kernel`] | Shared Kernel | Cross-context identity types — DDD Shared Kernel pattern |
//! | [`discovery`] | BC-1/BC-3 Agent & Workflow Discovery | `DiscoveryQuery`, `DiscoveryResult`, `DiscoveryResponse` value objects (ADR-075) |
//! | [`env_guard`] | Cross-cutting | Environment variable isolation guard for execution contexts |
//! | [`events`] | Cross-cutting | All domain events — single catalog used by the event bus (ADR-030) |
//! | [`repository`] | Cross-cutting | Repository traits for all aggregate roots |
//! | [`validation`] | BC-2 Execution | `ValidationConfig`, gradient validation types (ADR-017) |
//! | [`llm`] | Cross-cutting | `LLMProvider` trait, LLM request/response value objects |
//! | [`node_config`] | Infrastructure config | `NodeConfigManifest` parsed from `aegis-config.yaml` |
//! | [`unread_keys`] | Infrastructure config | The keys of a configuration file that nothing reads |
//! | [`cluster`] | BC-7 Infrastructure & Hosting | `NodeCluster` aggregate, `NodePeer`, `NodeRouter` (ADR-059) |
//! | [`canvas`] | BC-7 Storage Gateway | `CanvasSession` aggregate, `WorkspaceMode`, `CanvasTierLimits` (ADR-106) |
//! | [`credential`] | BC-11 Secrets & Identity | `UserCredentialBinding` aggregate, `CredentialGrant`, `CredentialBindingRepository` (ADR-078) |
//! | [`git_repo`] | BC-7 Storage Gateway | `GitRepoBinding` aggregate, `GitRef`, `CloneStrategy`, `GitRepoBindingRepository` (ADR-081) |
//! | [`git_repo_tier_limits`] | BC-7 Storage Gateway | `GitRepoTierLimits` per-`ZaruTier` gating (ADR-081) |
//! | [`script`] | BC-7 Storage Gateway | `Script` aggregate, `Visibility`, `ScriptRepository` (ADR-110 §D7) |
//! | [`script_tier_limits`] | BC-7 Storage Gateway | `ScriptTierLimits` per-`ZaruTier` gating (ADR-110 §D7) |
//! | [`iam`] | BC-13 IAM & Identity Federation | `IdentityRealm`, `UserIdentity`, `IdentityProvider` trait (ADR-041) |

pub mod admin_audit_log;
pub mod aegis_presets;
pub mod agent;
pub mod agent_output;
pub mod api_key;
pub mod api_scope;
pub mod app_connection;
pub mod billing;
pub mod bucket_lifecycle;
pub mod bucket_lock;
pub mod cache_pool;
pub mod canvas;
pub mod carbon_pipelines;
pub mod client_address;
pub mod cluster;
pub mod cluster_membership;
pub mod config_layer;
pub mod credential;
pub mod deploy_environment;
pub mod discovery;
pub mod disk_reserve;
pub mod dispatch;
pub mod edge;
pub mod edge_enrollment;
pub mod edge_fleet;
pub mod edge_ring;
pub mod edge_run;
pub mod edge_secrets;
pub mod edge_spoke;
pub mod env_guard;
pub mod events;
pub mod execution;
pub mod execution_event_receipt;
pub mod execution_token;
pub mod for_people;
pub mod fsal;
pub mod gate_answer;
pub mod git_host_keys;
pub mod git_repo;
pub mod git_repo_tier_limits;
pub mod global_scope;
pub mod goal;
pub mod harness;
pub mod host_state;
pub mod host_state_compared;
pub mod iam;
pub mod image_build;
pub mod kv_entry;
pub mod left_behind_repository;
pub mod llm;
pub mod local_config;
#[cfg(test)]
mod local_config_tests;
pub mod machine_read;
pub(crate) mod manifest_reading;
#[cfg(test)]
mod manifest_reading_tests;
pub mod matrix;
pub mod mcp;
pub mod model_api;
pub mod network_decision;
pub mod network_event;
pub mod network_layer;
pub mod network_policy;
pub mod node_config;
pub mod node_config_versions;
pub mod operator_escalation;
pub mod output_handler;
pub mod own_mcp;
pub mod path_sanitizer;
pub mod platform_values;
pub mod pod_health;
pub mod policy;
pub mod profile;
pub mod proposed_run;
pub mod provider_api;
pub mod provider_lists;
pub mod provider_read_confirmation;
pub mod provider_registration;
pub mod provider_state;
pub mod publish_binding;
pub mod rate_limit;
pub mod repository;
pub mod run_archive;
pub mod run_hold;
pub mod run_start;
pub mod run_tree;
pub mod runner_choice;
pub mod runtime;
pub mod runtime_registry;
pub mod schedule;
pub mod schema_limits;
mod schema_patterns;
pub mod schema_reference;
pub mod script;
pub mod script_tier_limits;
pub mod seal_session;
pub mod seal_session_repository;
pub mod secrets;
pub mod security_context;
pub mod shared_kernel;
pub mod shown_arguments;
pub mod state_abilities;
pub mod state_module;
pub mod state_versions;
pub mod step_image;
pub mod step_log;
pub mod step_output;
pub mod step_room;
pub mod stimulus;
pub mod storage;
pub mod supervisor;
pub mod task_signature;
pub mod team;
pub mod team_ownership;
pub mod team_plan_grant;
pub mod template_shape;
pub mod tenancy;
pub mod tenant;
pub mod tenant_schema;
pub mod text_pattern;
pub mod time_span;
pub mod tool_approval;
pub mod tool_requirement;
pub mod unread_keys;
pub mod validation;
pub mod vault_audit;
pub mod vision;
pub mod volume;
pub mod volume_lease;
pub mod volume_mount;
pub mod volume_usage;
pub mod webhook_source;
pub mod workflow;
pub mod workflow_registry;
pub mod workload_identity;
pub mod workload_identity_exchange;
pub mod workspace_secrets;
pub mod write_back;

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Domain Event Bus (ADR-030)
//!
//! In-memory pub/sub event bus based on `tokio::sync::broadcast`. Every domain
//! aggregate publishes [`DomainEvent`]s here; infrastructure adapters (CLI
//! streamer, SSE endpoint, Cortex indexer) subscribe independently.
//!
//! ## Event Flow
//!
//! ```text
//! Execution aggregate
//!   │  publish_execution_event(IterationCompleted { .. })
//!   ▼
//! EventBus  (broadcast channel, capacity 1000)
//!   ├── CLI subscriber  →  prints progress to terminal
//!   ├── SSE subscriber  →  streams to Zaru client WebSocket
//!   └── Cortex subscriber → indexes RefinementApplied patterns
//! ```
//!
//! ## Bounded Context Coverage
//!
//! The [`DomainEvent`] enum wraps events from **all** bounded contexts so a
//! single subscriber type can observe the whole system:
//!
//! | Variant | Source BC | ADR |
//! |---------|-----------|-----|
//! | `AgentLifecycle` | BC-1 | — |
//! | `Execution` | BC-2 | ADR-005 |
//! | `Workflow` | BC-3 | ADR-015 |
//! | `Volume` | BC-7 | ADR-032 |
//! | `Storage` | BC-7 | ADR-036 |
//! | `MCP` | BC-4/Tools | ADR-033 |
//! | `Learning` / `Cortex` | BC-5 | ADR-018 |
//! | `Policy` | BC-4 | — |
//! | `Stimulus` | BC-8 | ADR-021 |
//! | `ImageManagement` | BC-2 | ADR-045 |
//! | `Iam` | BC-13 | ADR-041 |
//! | `Secrets` | BC-11 | ADR-034 |
//! | `RateLimit` | Cross-cutting | ADR-072 |
//! | `Swarm` | BC-6 | ADR-039 |
//!
//! # Code Quality Principles
//!
//! - Keep publish/subscribe semantics in-memory and explicit for the current runtime model.
//! - Preserve typed domain events; do not smuggle transport-specific payloads through the bus.
//! - Fail predictably on lag or delivery issues so subscribers can make their own recovery choices.
//!
//! ## Phase Notes
//!
//! ⚠️ Phase 1 — In-memory only; events are lost on orchestrator restart.
//! Phase 2 will add a persistent event store for replay capability (ADR-030).
//!
//! See ADR-030 (Event Bus Architecture).

// Event Bus Implementation - Pub/Sub for Domain Events
//
// Provides in-memory event streaming using tokio broadcast channels.
// Enables real-time event streaming to CLI, SSE endpoints, and observers.
//
// For MVP: In-memory only (events lost on restart)
// Phase 2: Add persistent event store for replay capability

use crate::domain::agent::AgentId;
use crate::domain::cluster::ClusterEvent;
use crate::domain::events::{
    AgentLifecycleEvent, CanvasEvent, ContainerRunEvent, CredentialEvent, DriftEvent,
    ExecutionEvent, GitRepoEvent, GoalEvent, IamEvent, ImageManagementEvent, LearningEvent,
    MCPToolEvent, PolicyEvent, RateLimitEvent, ScriptEvent, SealEvent, SecretEvent, StimulusEvent,
    StorageEvent, SwarmEvent, TeamEvent, TenantEvent, ValidationEvent, VolumeEvent, WorkflowEvent,
};
use crate::domain::execution::ExecutionId;
use crate::domain::network_event::NetworkEvent;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{broadcast, Notify};
use tracing::{error, warn};

fn domain_event_type(event: &DomainEvent) -> &'static str {
    match event {
        DomainEvent::AgentLifecycle(_) => "agent_lifecycle",
        DomainEvent::Execution(_) => "execution",
        DomainEvent::Workflow(_) => "workflow",
        DomainEvent::Learning(_) => "learning",
        DomainEvent::Policy(_) => "policy",
        DomainEvent::Volume(_) => "volume",
        DomainEvent::Storage(_) => "storage",
        DomainEvent::MCP(_) => "mcp",
        DomainEvent::Seal(_) => "seal",
        DomainEvent::Stimulus(_) => "stimulus",
        DomainEvent::ImageManagement(_) => "image_management",
        DomainEvent::Iam(_) => "iam",
        DomainEvent::Secrets(_) => "secrets",
        DomainEvent::ContainerRun(_) => "container_run",
        DomainEvent::Tenant(_) => "tenant",
        DomainEvent::Cluster(_) => "cluster",
        DomainEvent::RateLimit(_) => "rate_limit",
        DomainEvent::Swarm(_) => "swarm",
        DomainEvent::Credential(_) => "credential",
        DomainEvent::GitRepo(_) => "git_repo",
        DomainEvent::Canvas(_) => "canvas",
        DomainEvent::Script(_) => "script",
        DomainEvent::Team(_) => "team",
        DomainEvent::Drift(_) => "drift",
        DomainEvent::Goal(_) => "goal",
        DomainEvent::Network(_) => "network",
    }
}

/// The event's category, as the relay names it (ADR-152 D3).
pub fn category_of(event: &DomainEvent) -> &'static str {
    domain_event_type(event)
}

/// Unified domain event type for the event bus
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    AgentLifecycle(AgentLifecycleEvent),
    Execution(ExecutionEvent),
    Workflow(WorkflowEvent),
    Learning(LearningEvent),
    Policy(crate::domain::events::PolicyEvent),
    Volume(VolumeEvent),
    Storage(StorageEvent),
    MCP(MCPToolEvent),
    Seal(SealEvent),
    /// BC-8 Stimulus-Response events (ADR-021)
    Stimulus(StimulusEvent),
    /// BC-2 container image pull lifecycle events (ADR-045)
    ImageManagement(ImageManagementEvent),
    /// BC-13 IAM & Identity Federation events (ADR-041)
    Iam(IamEvent),
    /// BC-11 Secrets & Identity Management events (ADR-034)
    Secrets(SecretEvent),
    /// BC-3 CI/CD container step lifecycle events (ADR-050)
    ContainerRun(ContainerRunEvent),
    /// Tenant lifecycle and audit events (ADR-056)
    Tenant(TenantEvent),
    /// BC-16 Cluster topology and node lifecycle events (ADR-059)
    Cluster(ClusterEvent),
    /// Rate limit enforcement events (ADR-072)
    RateLimit(RateLimitEvent),
    /// BC-6 Swarm Coordination events (ADR-039)
    Swarm(SwarmEvent),
    /// BC-11 Credential binding lifecycle events (ADR-078)
    Credential(CredentialEvent),
    /// BC-7 Git repository binding lifecycle events (ADR-081)
    GitRepo(GitRepoEvent),
    /// BC-7 Vibe-Code Canvas session lifecycle events (ADR-106)
    Canvas(CanvasEvent),
    /// BC-7 Script persistence lifecycle events (ADR-110 §D7)
    Script(ScriptEvent),
    /// Team tenancy lifecycle and audit events (ADR-111)
    Team(TeamEvent),
    /// Cross-context drift events — cached external IDs discovered to be
    /// missing or stale at point of use (self-healing sweep).
    Drift(DriftEvent),
    /// A goal's evaluations and closing (AEGIS ADR-131 D8)
    Goal(GoalEvent),
    /// The network layer's decisions on a run's connections (AEGIS ADR-169
    /// D11)
    Network(NetworkEvent),
}

impl DomainEvent {
    pub fn execution_id(&self) -> Option<ExecutionId> {
        match self {
            DomainEvent::AgentLifecycle(_)
            | DomainEvent::Stimulus(_)
            | DomainEvent::Iam(_)
            | DomainEvent::Tenant(_)
            | DomainEvent::RateLimit(_)
            | DomainEvent::Credential(_)
            | DomainEvent::GitRepo(_)
            | DomainEvent::Canvas(_)
            | DomainEvent::Script(_)
            | DomainEvent::Team(_)
            | DomainEvent::Drift(_)
            | DomainEvent::Goal(_) => None,
            DomainEvent::Network(event) => Some(ExecutionId(event.context().execution_id)),
            DomainEvent::Execution(event) => Some(match event {
                ExecutionEvent::ExecutionStarted { execution_id, .. }
                | ExecutionEvent::IterationStarted { execution_id, .. }
                | ExecutionEvent::IterationCompleted { execution_id, .. }
                | ExecutionEvent::IterationFailed { execution_id, .. }
                | ExecutionEvent::RefinementApplied { execution_id, .. }
                | ExecutionEvent::ExecutionCompleted { execution_id, .. }
                | ExecutionEvent::ExecutionFailed { execution_id, .. }
                | ExecutionEvent::ExecutionCancelled { execution_id, .. }
                | ExecutionEvent::ExecutionTimedOut { execution_id, .. }
                | ExecutionEvent::ConsoleOutput { execution_id, .. }
                | ExecutionEvent::LlmInteraction { execution_id, .. }
                | ExecutionEvent::LlmCallFailed { execution_id, .. }
                | ExecutionEvent::ToolDispatched { execution_id, .. }
                | ExecutionEvent::ToolDispatchEnded { execution_id, .. }
                | ExecutionEvent::InstanceSpawned { execution_id, .. }
                | ExecutionEvent::InstanceTerminated { execution_id, .. }
                | ExecutionEvent::ChildExecutionSpawned { execution_id, .. }
                | ExecutionEvent::ChildExecutionCompleted { execution_id, .. } => *execution_id,
                ExecutionEvent::Validation(validation) => match validation {
                    ValidationEvent::GradientValidationPerformed { execution_id, .. }
                    | ValidationEvent::MultiJudgeConsensus { execution_id, .. }
                    | ValidationEvent::JudgeFault { execution_id, .. } => *execution_id,
                },
                ExecutionEvent::OutputHandlerStarted { execution_id, .. }
                | ExecutionEvent::OutputHandlerCompleted { execution_id, .. }
                | ExecutionEvent::OutputHandlerFailed { execution_id, .. } => *execution_id,
                ExecutionEvent::RepositoryPrepared { execution_id, .. }
                | ExecutionEvent::RepositoryCommitted { execution_id, .. }
                | ExecutionEvent::RepositoryPushed { execution_id, .. }
                | ExecutionEvent::RepositoryLanded { execution_id, .. }
                | ExecutionEvent::ContainerStepUsed { execution_id, .. } => *execution_id,
            }),
            DomainEvent::Workflow(event) => Some(match event {
                WorkflowEvent::WorkflowExecutionStarted { execution_id, .. }
                | WorkflowEvent::WorkflowStateEntered { execution_id, .. }
                | WorkflowEvent::WorkflowHumanInputRequested { execution_id, .. }
                | WorkflowEvent::WorkflowStateExited { execution_id, .. }
                | WorkflowEvent::WorkflowIterationStarted { execution_id, .. }
                | WorkflowEvent::WorkflowIterationCompleted { execution_id, .. }
                | WorkflowEvent::WorkflowIterationFailed { execution_id, .. }
                | WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
                | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
                | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. } => *execution_id,
                WorkflowEvent::SubworkflowTriggered {
                    parent_execution_id,
                    ..
                }
                | WorkflowEvent::SubworkflowCompleted {
                    parent_execution_id,
                    ..
                }
                | WorkflowEvent::SubworkflowFailed {
                    parent_execution_id,
                    ..
                } => *parent_execution_id,
                WorkflowEvent::WorkflowRegistered { .. }
                | WorkflowEvent::WorkflowScopeChanged { .. }
                | WorkflowEvent::WorkflowRemoved { .. }
                | WorkflowEvent::IntentExecutionPipelineStarted { .. }
                | WorkflowEvent::IntentExecutionPipelineCompleted { .. }
                | WorkflowEvent::IntentExecutionPipelineFailed { .. } => return None,
            }),
            DomainEvent::Learning(event) => Some(match event {
                LearningEvent::PatternDiscovered { execution_id, .. }
                | LearningEvent::PatternReinforced { execution_id, .. }
                | LearningEvent::PatternDecayed { execution_id, .. } => *execution_id,
            }),
            DomainEvent::Policy(_) => None,
            DomainEvent::Volume(event) => match event {
                VolumeEvent::VolumeCreated { execution_id, .. } => *execution_id,
                VolumeEvent::VolumeAttached { .. }
                | VolumeEvent::VolumeDetached { .. }
                | VolumeEvent::VolumeDeleted { .. }
                | VolumeEvent::VolumeExpired { .. }
                | VolumeEvent::VolumeMountFailed { .. }
                | VolumeEvent::VolumeQuotaExceeded { .. }
                | VolumeEvent::UserVolumeCreated { .. }
                | VolumeEvent::UserVolumeRenamed { .. }
                | VolumeEvent::UserVolumeDeleted { .. }
                | VolumeEvent::UserVolumeQuotaWarning { .. } => None,
            },
            DomainEvent::Storage(event) => match event {
                StorageEvent::FileOpened { execution_id, .. }
                | StorageEvent::FileRead { execution_id, .. }
                | StorageEvent::FileWritten { execution_id, .. }
                | StorageEvent::FileClosed { execution_id, .. }
                | StorageEvent::DirectoryListed { execution_id, .. }
                | StorageEvent::FileCreated { execution_id, .. }
                | StorageEvent::FileDeleted { execution_id, .. }
                | StorageEvent::PathTraversalBlocked { execution_id, .. }
                | StorageEvent::FilesystemPolicyViolation { execution_id, .. }
                | StorageEvent::QuotaExceeded { execution_id, .. }
                | StorageEvent::UnauthorizedVolumeAccess { execution_id, .. } => *execution_id,
            },
            DomainEvent::MCP(event) => match event {
                MCPToolEvent::InvocationRequested { execution_id, .. }
                | MCPToolEvent::InvocationCompleted { execution_id, .. }
                | MCPToolEvent::InvocationFailed { execution_id, .. }
                | MCPToolEvent::PolicyViolation { execution_id, .. }
                | MCPToolEvent::ApprovalRequested { execution_id, .. }
                | MCPToolEvent::ApprovalDecided { execution_id, .. } => Some(*execution_id),
            },
            DomainEvent::Seal(event) => match event {
                SealEvent::AttestationCompleted { execution_id, .. }
                | SealEvent::SessionCreated { execution_id, .. }
                | SealEvent::PolicyViolationBlocked { execution_id, .. } => Some(*execution_id),
                SealEvent::SessionRevoked { .. } => None,
            },
            DomainEvent::ImageManagement(event) => Some(match event {
                ImageManagementEvent::ImagePullStarted { execution_id, .. }
                | ImageManagementEvent::ImagePullCompleted { execution_id, .. }
                | ImageManagementEvent::ImagePullFailed { execution_id, .. } => *execution_id,
            }),
            DomainEvent::Secrets(event) => match event {
                SecretEvent::SecretRetrieved { access_context, .. }
                | SecretEvent::SecretWritten { access_context, .. }
                | SecretEvent::DynamicSecretGenerated { access_context, .. }
                | SecretEvent::LeaseRenewed { access_context, .. }
                | SecretEvent::LeaseRevoked { access_context, .. }
                | SecretEvent::SecretAccessDenied { access_context, .. } => {
                    access_context.execution_id
                }
            },
            DomainEvent::ContainerRun(event) => Some(match event {
                ContainerRunEvent::ContainerRunStarted { execution_id, .. }
                | ContainerRunEvent::ContainerRunCompleted { execution_id, .. }
                | ContainerRunEvent::ContainerRunFailed { execution_id, .. }
                | ContainerRunEvent::ContainerRunOutput { execution_id, .. }
                | ContainerRunEvent::ParallelContainerRunAggregated { execution_id, .. } => {
                    *execution_id
                }
            }),
            DomainEvent::Cluster(event) => match event {
                ClusterEvent::ExecutionForwarded { execution_id, .. } => Some(*execution_id),
                ClusterEvent::NodeAttested { .. }
                | ClusterEvent::NodeRegistered { .. }
                | ClusterEvent::NodeDeregistered { .. }
                | ClusterEvent::NodeUnhealthy { .. }
                | ClusterEvent::ClusterConfigPushed { .. }
                | ClusterEvent::EdgeEnrolled { .. }
                | ClusterEvent::EdgeConnected { .. }
                | ClusterEvent::EdgeDisconnected { .. }
                | ClusterEvent::EdgeCommandDispatched { .. }
                | ClusterEvent::EdgeRevoked { .. }
                | ClusterEvent::EdgeTagsChanged { .. }
                | ClusterEvent::EdgeGroupCreated { .. }
                | ClusterEvent::EdgeGroupUpdated { .. }
                | ClusterEvent::EdgeGroupDeleted { .. }
                | ClusterEvent::FleetCommandStarted { .. }
                | ClusterEvent::FleetCommandCompleted { .. }
                | ClusterEvent::FleetCommandCancelled { .. } => None,
            },
            DomainEvent::Swarm(event) => match event {
                SwarmEvent::ChildSpawned { execution_id, .. }
                | SwarmEvent::LockAcquired { execution_id, .. } => Some(*execution_id),
                _ => None,
            },
        }
    }

    pub fn agent_id(&self) -> Option<AgentId> {
        match self {
            DomainEvent::AgentLifecycle(event) => Some(match event {
                AgentLifecycleEvent::AgentDeployed { agent_id, .. }
                | AgentLifecycleEvent::AgentPaused { agent_id, .. }
                | AgentLifecycleEvent::AgentResumed { agent_id, .. }
                | AgentLifecycleEvent::AgentUpdated { agent_id, .. }
                | AgentLifecycleEvent::AgentRemoved { agent_id, .. }
                | AgentLifecycleEvent::AgentFailed { agent_id, .. }
                | AgentLifecycleEvent::AgentScopeChanged { agent_id, .. } => *agent_id,
            }),
            DomainEvent::Execution(event) => match event {
                ExecutionEvent::ExecutionStarted { agent_id, .. }
                | ExecutionEvent::IterationStarted { agent_id, .. }
                | ExecutionEvent::IterationCompleted { agent_id, .. }
                | ExecutionEvent::IterationFailed { agent_id, .. }
                | ExecutionEvent::RefinementApplied { agent_id, .. }
                | ExecutionEvent::ExecutionCompleted { agent_id, .. }
                | ExecutionEvent::ExecutionFailed { agent_id, .. }
                | ExecutionEvent::ExecutionCancelled { agent_id, .. }
                | ExecutionEvent::ExecutionTimedOut { agent_id, .. }
                | ExecutionEvent::ConsoleOutput { agent_id, .. }
                | ExecutionEvent::LlmInteraction { agent_id, .. }
                | ExecutionEvent::LlmCallFailed { agent_id, .. }
                | ExecutionEvent::ToolDispatched { agent_id, .. }
                | ExecutionEvent::ToolDispatchEnded { agent_id, .. }
                | ExecutionEvent::InstanceSpawned { agent_id, .. }
                | ExecutionEvent::InstanceTerminated { agent_id, .. }
                | ExecutionEvent::ChildExecutionSpawned { agent_id, .. }
                | ExecutionEvent::ChildExecutionCompleted { agent_id, .. } => Some(*agent_id),
                ExecutionEvent::Validation(validation) => match validation {
                    ValidationEvent::GradientValidationPerformed { agent_id, .. }
                    | ValidationEvent::MultiJudgeConsensus { agent_id, .. } => Some(*agent_id),
                    ValidationEvent::JudgeFault { .. } => None,
                },
                ExecutionEvent::OutputHandlerStarted { .. }
                | ExecutionEvent::OutputHandlerCompleted { .. }
                | ExecutionEvent::OutputHandlerFailed { .. } => None,
                ExecutionEvent::RepositoryPrepared { agent_id, .. }
                | ExecutionEvent::RepositoryCommitted { agent_id, .. }
                | ExecutionEvent::RepositoryPushed { agent_id, .. } => Some(*agent_id),
                // The workflow interpreter's own steps: no agent made them.
                ExecutionEvent::RepositoryLanded { .. }
                | ExecutionEvent::ContainerStepUsed { .. } => None,
            },
            DomainEvent::Workflow(_)
            | DomainEvent::Volume(_)
            | DomainEvent::Storage(_)
            | DomainEvent::Tenant(_) => None,
            DomainEvent::Learning(event) => Some(match event {
                LearningEvent::PatternDiscovered { agent_id, .. }
                | LearningEvent::PatternReinforced { agent_id, .. }
                | LearningEvent::PatternDecayed { agent_id, .. } => *agent_id,
            }),
            DomainEvent::Policy(event) => Some(match event {
                PolicyEvent::PolicyViolationAttempted { agent_id, .. }
                | PolicyEvent::PolicyViolationBlocked { agent_id, .. } => *agent_id,
            }),
            DomainEvent::MCP(event) => match event {
                MCPToolEvent::InvocationRequested { agent_id, .. }
                | MCPToolEvent::InvocationCompleted { agent_id, .. }
                | MCPToolEvent::InvocationFailed { agent_id, .. }
                | MCPToolEvent::PolicyViolation { agent_id, .. }
                | MCPToolEvent::ApprovalRequested { agent_id, .. }
                | MCPToolEvent::ApprovalDecided { agent_id, .. } => Some(*agent_id),
            },
            DomainEvent::Seal(event) => Some(match event {
                SealEvent::AttestationCompleted { agent_id, .. }
                | SealEvent::SessionCreated { agent_id, .. }
                | SealEvent::SessionRevoked { agent_id, .. }
                | SealEvent::PolicyViolationBlocked { agent_id, .. } => *agent_id,
            }),
            DomainEvent::Stimulus(_) | DomainEvent::ImageManagement(_) | DomainEvent::Iam(_) => {
                None
            }
            DomainEvent::Secrets(event) => match event {
                SecretEvent::SecretRetrieved { access_context, .. }
                | SecretEvent::SecretWritten { access_context, .. }
                | SecretEvent::DynamicSecretGenerated { access_context, .. }
                | SecretEvent::LeaseRenewed { access_context, .. }
                | SecretEvent::LeaseRevoked { access_context, .. }
                | SecretEvent::SecretAccessDenied { access_context, .. } => access_context.agent_id,
            },
            DomainEvent::ContainerRun(_)
            | DomainEvent::Cluster(_)
            | DomainEvent::RateLimit(_)
            | DomainEvent::Swarm(_)
            | DomainEvent::Credential(_)
            | DomainEvent::GitRepo(_)
            | DomainEvent::Canvas(_)
            | DomainEvent::Script(_)
            | DomainEvent::Team(_)
            | DomainEvent::Drift(_)
            | DomainEvent::Goal(_)
            | DomainEvent::Network(_) => None,
        }
    }

    pub fn timestamp(&self) -> DateTime<Utc> {
        match self {
            DomainEvent::AgentLifecycle(event) => match event {
                AgentLifecycleEvent::AgentDeployed { deployed_at, .. } => *deployed_at,
                AgentLifecycleEvent::AgentPaused { paused_at, .. } => *paused_at,
                AgentLifecycleEvent::AgentResumed { resumed_at, .. } => *resumed_at,
                AgentLifecycleEvent::AgentUpdated { updated_at, .. } => *updated_at,
                AgentLifecycleEvent::AgentRemoved { removed_at, .. } => *removed_at,
                AgentLifecycleEvent::AgentFailed { failed_at, .. } => *failed_at,
                AgentLifecycleEvent::AgentScopeChanged { changed_at, .. } => *changed_at,
            },
            DomainEvent::Execution(event) => match event {
                ExecutionEvent::ExecutionStarted { started_at, .. } => *started_at,
                ExecutionEvent::IterationStarted { started_at, .. } => *started_at,
                ExecutionEvent::IterationCompleted { completed_at, .. } => *completed_at,
                ExecutionEvent::IterationFailed { failed_at, .. } => *failed_at,
                ExecutionEvent::RefinementApplied { applied_at, .. } => *applied_at,
                ExecutionEvent::ExecutionCompleted { completed_at, .. } => *completed_at,
                ExecutionEvent::ExecutionFailed { failed_at, .. } => *failed_at,
                ExecutionEvent::ExecutionCancelled { cancelled_at, .. } => *cancelled_at,
                ExecutionEvent::ExecutionTimedOut { timed_out_at, .. } => *timed_out_at,
                ExecutionEvent::ConsoleOutput { timestamp, .. } => *timestamp,
                ExecutionEvent::LlmInteraction { timestamp, .. } => *timestamp,
                ExecutionEvent::LlmCallFailed { timestamp, .. } => *timestamp,
                ExecutionEvent::ToolDispatched { dispatched_at, .. } => *dispatched_at,
                ExecutionEvent::ToolDispatchEnded { ended_at, .. } => *ended_at,
                ExecutionEvent::InstanceSpawned { spawned_at, .. } => *spawned_at,
                ExecutionEvent::InstanceTerminated { terminated_at, .. } => *terminated_at,
                ExecutionEvent::ChildExecutionSpawned { spawned_at, .. } => *spawned_at,
                ExecutionEvent::ChildExecutionCompleted { completed_at, .. } => *completed_at,
                ExecutionEvent::Validation(validation) => match validation {
                    ValidationEvent::GradientValidationPerformed { validated_at, .. } => {
                        *validated_at
                    }
                    ValidationEvent::MultiJudgeConsensus { reached_at, .. } => *reached_at,
                    ValidationEvent::JudgeFault { faulted_at, .. } => *faulted_at,
                },
                ExecutionEvent::OutputHandlerStarted { .. }
                | ExecutionEvent::OutputHandlerCompleted { .. }
                | ExecutionEvent::OutputHandlerFailed { .. } => Utc::now(),
                ExecutionEvent::RepositoryPrepared { prepared_at, .. } => *prepared_at,
                ExecutionEvent::RepositoryCommitted { committed_at, .. } => *committed_at,
                ExecutionEvent::RepositoryPushed { pushed_at, .. } => *pushed_at,
                ExecutionEvent::RepositoryLanded { landed_at, .. } => *landed_at,
                ExecutionEvent::ContainerStepUsed { ended_at, .. } => *ended_at,
            },
            DomainEvent::Workflow(event) => match event {
                WorkflowEvent::WorkflowRegistered { registered_at, .. } => *registered_at,
                WorkflowEvent::WorkflowExecutionStarted { started_at, .. } => *started_at,
                WorkflowEvent::WorkflowStateEntered { entered_at, .. } => *entered_at,
                WorkflowEvent::WorkflowHumanInputRequested { requested_at, .. } => *requested_at,
                WorkflowEvent::WorkflowStateExited { exited_at, .. } => *exited_at,
                WorkflowEvent::WorkflowIterationStarted { started_at, .. } => *started_at,
                WorkflowEvent::WorkflowIterationCompleted { completed_at, .. } => *completed_at,
                WorkflowEvent::WorkflowIterationFailed { failed_at, .. } => *failed_at,
                WorkflowEvent::WorkflowExecutionCompleted { completed_at, .. } => *completed_at,
                WorkflowEvent::WorkflowExecutionFailed { failed_at, .. } => *failed_at,
                WorkflowEvent::WorkflowExecutionCancelled { cancelled_at, .. } => *cancelled_at,
                WorkflowEvent::SubworkflowTriggered { triggered_at, .. } => *triggered_at,
                WorkflowEvent::SubworkflowCompleted { completed_at, .. } => *completed_at,
                WorkflowEvent::SubworkflowFailed { failed_at, .. } => *failed_at,
                WorkflowEvent::WorkflowScopeChanged { changed_at, .. } => *changed_at,
                WorkflowEvent::IntentExecutionPipelineStarted { started_at, .. } => *started_at,
                WorkflowEvent::IntentExecutionPipelineCompleted { completed_at, .. } => {
                    *completed_at
                }
                WorkflowEvent::IntentExecutionPipelineFailed { failed_at, .. } => *failed_at,
                WorkflowEvent::WorkflowRemoved { removed_at, .. } => *removed_at,
            },
            DomainEvent::Learning(event) => match event {
                LearningEvent::PatternDiscovered { discovered_at, .. } => *discovered_at,
                LearningEvent::PatternReinforced { reinforced_at, .. } => *reinforced_at,
                LearningEvent::PatternDecayed { decayed_at, .. } => *decayed_at,
            },
            DomainEvent::Policy(event) => match event {
                PolicyEvent::PolicyViolationAttempted { attempted_at, .. } => *attempted_at,
                PolicyEvent::PolicyViolationBlocked { blocked_at, .. } => *blocked_at,
            },
            DomainEvent::Volume(event) => match event {
                VolumeEvent::VolumeCreated { created_at, .. } => *created_at,
                VolumeEvent::VolumeAttached { attached_at, .. } => *attached_at,
                VolumeEvent::VolumeDetached { detached_at, .. } => *detached_at,
                VolumeEvent::VolumeDeleted { deleted_at, .. } => *deleted_at,
                VolumeEvent::VolumeExpired { expired_at, .. } => *expired_at,
                VolumeEvent::VolumeMountFailed { failed_at, .. } => *failed_at,
                VolumeEvent::VolumeQuotaExceeded { exceeded_at, .. } => *exceeded_at,
                VolumeEvent::UserVolumeCreated { created_at, .. } => *created_at,
                VolumeEvent::UserVolumeRenamed { renamed_at, .. } => *renamed_at,
                VolumeEvent::UserVolumeDeleted { deleted_at, .. } => *deleted_at,
                VolumeEvent::UserVolumeQuotaWarning { warned_at, .. } => *warned_at,
            },
            DomainEvent::Storage(event) => match event {
                StorageEvent::FileOpened { opened_at, .. } => *opened_at,
                StorageEvent::FileRead { read_at, .. } => *read_at,
                StorageEvent::FileWritten { written_at, .. } => *written_at,
                StorageEvent::FileClosed { closed_at, .. } => *closed_at,
                StorageEvent::DirectoryListed { listed_at, .. } => *listed_at,
                StorageEvent::FileCreated { created_at, .. } => *created_at,
                StorageEvent::FileDeleted { deleted_at, .. } => *deleted_at,
                StorageEvent::PathTraversalBlocked { blocked_at, .. } => *blocked_at,
                StorageEvent::FilesystemPolicyViolation { violated_at, .. } => *violated_at,
                StorageEvent::QuotaExceeded { exceeded_at, .. } => *exceeded_at,
                StorageEvent::UnauthorizedVolumeAccess { attempted_at, .. } => *attempted_at,
            },
            DomainEvent::MCP(event) => match event {
                MCPToolEvent::InvocationRequested { requested_at, .. } => *requested_at,
                MCPToolEvent::InvocationCompleted { completed_at, .. } => *completed_at,
                MCPToolEvent::InvocationFailed { failed_at, .. } => *failed_at,
                MCPToolEvent::PolicyViolation { blocked_at, .. } => *blocked_at,
                MCPToolEvent::ApprovalRequested { requested_at, .. } => *requested_at,
                MCPToolEvent::ApprovalDecided { decided_at, .. } => *decided_at,
            },
            DomainEvent::Seal(event) => match event {
                SealEvent::AttestationCompleted { attested_at, .. } => *attested_at,
                SealEvent::SessionCreated { created_at, .. } => *created_at,
                SealEvent::SessionRevoked { revoked_at, .. } => *revoked_at,
                SealEvent::PolicyViolationBlocked { blocked_at, .. } => *blocked_at,
            },
            DomainEvent::Stimulus(event) => match event {
                StimulusEvent::StimulusReceived { received_at, .. } => *received_at,
                StimulusEvent::StimulusClassified { classified_at, .. } => *classified_at,
                StimulusEvent::StimulusRejected { rejected_at, .. } => *rejected_at,
                StimulusEvent::ClassificationFailed { failed_at, .. } => *failed_at,
            },
            DomainEvent::ImageManagement(event) => match event {
                ImageManagementEvent::ImagePullStarted { started_at, .. } => *started_at,
                ImageManagementEvent::ImagePullCompleted { completed_at, .. } => *completed_at,
                ImageManagementEvent::ImagePullFailed { failed_at, .. } => *failed_at,
            },
            DomainEvent::Iam(event) => match event {
                IamEvent::UserAuthenticated {
                    authenticated_at, ..
                } => *authenticated_at,
                IamEvent::TokenValidationFailed { attempted_at, .. } => *attempted_at,
                IamEvent::RealmRegistered { registered_at, .. } => *registered_at,
                IamEvent::TenantRealmProvisioned { provisioned_at, .. } => *provisioned_at,
                IamEvent::ServiceAccountProvisioned { provisioned_at, .. } => *provisioned_at,
                IamEvent::ServiceAccountRevoked { revoked_at, .. } => *revoked_at,
                IamEvent::JwksCacheRefreshed { refreshed_at, .. } => *refreshed_at,
                IamEvent::JwksCacheRefreshFailed { failed_at, .. } => *failed_at,
                IamEvent::ApiKeyChanged { changed_at, .. } => *changed_at,
                IamEvent::McpConnectionChanged { changed_at, .. } => *changed_at,
            },
            DomainEvent::Secrets(event) => match event {
                SecretEvent::SecretRetrieved { retrieved_at, .. } => *retrieved_at,
                SecretEvent::SecretWritten { written_at, .. } => *written_at,
                SecretEvent::DynamicSecretGenerated { generated_at, .. } => *generated_at,
                SecretEvent::LeaseRenewed { renewed_at, .. } => *renewed_at,
                SecretEvent::LeaseRevoked { revoked_at, .. } => *revoked_at,
                SecretEvent::SecretAccessDenied { denied_at, .. } => *denied_at,
            },
            DomainEvent::ContainerRun(event) => match event {
                ContainerRunEvent::ContainerRunStarted { started_at, .. } => *started_at,
                ContainerRunEvent::ContainerRunCompleted { completed_at, .. } => *completed_at,
                ContainerRunEvent::ContainerRunFailed { failed_at, .. } => *failed_at,
                ContainerRunEvent::ContainerRunOutput { received_at, .. } => *received_at,
                ContainerRunEvent::ParallelContainerRunAggregated { aggregated_at, .. } => {
                    *aggregated_at
                }
            },
            DomainEvent::Tenant(event) => match event {
                TenantEvent::TenantProvisioned { provisioned_at, .. } => *provisioned_at,
                TenantEvent::TenantSuspended { suspended_at, .. } => *suspended_at,
                TenantEvent::TenantSoftDeleted { deleted_at, .. } => *deleted_at,
                TenantEvent::AdminCrossTenantAccess { accessed_at, .. } => *accessed_at,
                TenantEvent::TenantQuotaExceeded { exceeded_at, .. } => *exceeded_at,
                TenantEvent::UserTenantProvisioned { provisioned_at, .. } => *provisioned_at,
                TenantEvent::TenantHardDeleted {
                    hard_deleted_at, ..
                } => *hard_deleted_at,
                TenantEvent::TenantQuotaUpdated { updated_at, .. } => *updated_at,
            },
            DomainEvent::Cluster(event) => match event {
                ClusterEvent::NodeAttested { attested_at, .. } => *attested_at,
                ClusterEvent::NodeRegistered { registered_at, .. } => *registered_at,
                ClusterEvent::NodeDeregistered {
                    deregistered_at, ..
                } => *deregistered_at,
                ClusterEvent::NodeUnhealthy { marked_at, .. } => *marked_at,
                ClusterEvent::ExecutionForwarded { forwarded_at, .. } => *forwarded_at,
                ClusterEvent::ClusterConfigPushed { pushed_at, .. } => *pushed_at,
                ClusterEvent::EdgeEnrolled { enrolled_at, .. } => *enrolled_at,
                ClusterEvent::EdgeConnected { connected_at, .. } => *connected_at,
                ClusterEvent::EdgeDisconnected {
                    disconnected_at, ..
                } => *disconnected_at,
                ClusterEvent::EdgeCommandDispatched { dispatched_at, .. } => *dispatched_at,
                ClusterEvent::EdgeRevoked { revoked_at, .. } => *revoked_at,
                ClusterEvent::EdgeTagsChanged { changed_at, .. } => *changed_at,
                ClusterEvent::EdgeGroupCreated { created_at, .. } => *created_at,
                ClusterEvent::EdgeGroupUpdated { updated_at, .. } => *updated_at,
                ClusterEvent::EdgeGroupDeleted { deleted_at, .. } => *deleted_at,
                ClusterEvent::FleetCommandStarted { started_at, .. } => *started_at,
                ClusterEvent::FleetCommandCompleted { completed_at, .. } => *completed_at,
                ClusterEvent::FleetCommandCancelled { cancelled_at, .. } => *cancelled_at,
            },
            DomainEvent::RateLimit(event) => match event {
                RateLimitEvent::Exceeded { timestamp, .. }
                | RateLimitEvent::Warning { timestamp, .. } => *timestamp,
            },
            DomainEvent::Swarm(event) => match event {
                SwarmEvent::SwarmCreated { created_at, .. } => *created_at,
                SwarmEvent::ChildSpawned { spawned_at, .. } => *spawned_at,
                SwarmEvent::SwarmDissolved { dissolved_at, .. } => *dissolved_at,
                SwarmEvent::LockAcquired { .. }
                | SwarmEvent::LockReleased { .. }
                | SwarmEvent::MessageBroadcast { .. } => Utc::now(),
            },
            DomainEvent::Credential(_) => Utc::now(),
            DomainEvent::GitRepo(event) => match event {
                GitRepoEvent::BindingCreated { created_at, .. } => *created_at,
                GitRepoEvent::CloneStarted { started_at, .. } => *started_at,
                GitRepoEvent::CloneCompleted { completed_at, .. } => *completed_at,
                GitRepoEvent::CloneFailed { failed_at, .. } => *failed_at,
                GitRepoEvent::RefreshStarted { started_at, .. } => *started_at,
                GitRepoEvent::RefreshCompleted { completed_at, .. } => *completed_at,
                GitRepoEvent::RefreshFailed { failed_at, .. } => *failed_at,
                GitRepoEvent::WebhookReceived { received_at, .. } => *received_at,
                GitRepoEvent::BindingDeleted { deleted_at, .. } => *deleted_at,
                GitRepoEvent::CommitMade { committed_at, .. } => *committed_at,
                GitRepoEvent::PushCompleted { pushed_at, .. } => *pushed_at,
            },
            DomainEvent::Canvas(event) => match event {
                CanvasEvent::SessionCreated { created_at, .. } => *created_at,
                CanvasEvent::FilesWrittenByAgent { written_at, .. } => *written_at,
                CanvasEvent::GitCommitMade { committed_at, .. } => *committed_at,
                CanvasEvent::GitPushed { pushed_at, .. } => *pushed_at,
                CanvasEvent::SessionTerminated { terminated_at, .. } => *terminated_at,
                CanvasEvent::WorkspaceVolumeOrphaned { observed_at, .. } => *observed_at,
            },
            DomainEvent::Script(event) => match event {
                ScriptEvent::Created { created_at, .. } => *created_at,
                ScriptEvent::Updated { updated_at, .. } => *updated_at,
                ScriptEvent::Deleted { deleted_at, .. } => *deleted_at,
            },
            DomainEvent::Team(event) => match event {
                TeamEvent::TeamProvisioned { provisioned_at, .. } => *provisioned_at,
                TeamEvent::InvitationSent { sent_at, .. } => *sent_at,
                TeamEvent::InvitationAccepted { accepted_at, .. } => *accepted_at,
                TeamEvent::InvitationCancelled { cancelled_at, .. } => *cancelled_at,
                TeamEvent::InvitationExpired { expired_at, .. } => *expired_at,
                TeamEvent::MembershipRevoked { revoked_at, .. } => *revoked_at,
                TeamEvent::MembershipRoleChanged { changed_at, .. } => *changed_at,
                TeamEvent::SeatCountChanged { changed_at, .. } => *changed_at,
                TeamEvent::StatusChanged { changed_at, .. } => *changed_at,
                TeamEvent::OwnershipOffered { offered_at, .. } => *offered_at,
                TeamEvent::OwnershipOfferClosed { closed_at, .. } => *closed_at,
                TeamEvent::OwnershipTransferred { transferred_at, .. } => *transferred_at,
                TeamEvent::TenantContextSwitched { switched_at, .. } => *switched_at,
            },
            DomainEvent::Drift(event) => match event {
                DriftEvent::KeycloakUserMissing { detected_at, .. }
                | DriftEvent::KeycloakRealmMissing { detected_at, .. }
                | DriftEvent::StripeCustomerMissing { detected_at, .. }
                | DriftEvent::StripeSubscriptionMissing { detected_at, .. }
                | DriftEvent::OrphanSubscription { detected_at, .. }
                | DriftEvent::DuplicateStripeCustomer { detected_at, .. }
                | DriftEvent::TeamMembershipsSyncFailed { detected_at, .. } => *detected_at,
            },
            DomainEvent::Goal(event) => match event {
                GoalEvent::GoalEvaluated { evaluated_at, .. } => *evaluated_at,
                GoalEvent::GoalClosed { closed_at, .. } => *closed_at,
            },
            DomainEvent::Network(event) => event.at(),
        }
    }

    pub fn event_type_name(&self) -> &'static str {
        match self {
            DomainEvent::AgentLifecycle(event) => match event {
                AgentLifecycleEvent::AgentDeployed { .. } => "agent_deployed",
                AgentLifecycleEvent::AgentPaused { .. } => "agent_paused",
                AgentLifecycleEvent::AgentResumed { .. } => "agent_resumed",
                AgentLifecycleEvent::AgentUpdated { .. } => "agent_updated",
                AgentLifecycleEvent::AgentRemoved { .. } => "agent_removed",
                AgentLifecycleEvent::AgentFailed { .. } => "agent_failed",
                AgentLifecycleEvent::AgentScopeChanged { .. } => "agent_scope_changed",
            },
            DomainEvent::Execution(event) => match event {
                ExecutionEvent::ExecutionStarted { .. } => "execution_started",
                ExecutionEvent::IterationStarted { .. } => "iteration_started",
                ExecutionEvent::IterationCompleted { .. } => "iteration_completed",
                ExecutionEvent::IterationFailed { .. } => "iteration_failed",
                ExecutionEvent::RefinementApplied { .. } => "refinement_applied",
                ExecutionEvent::ExecutionCompleted { .. } => "execution_completed",
                ExecutionEvent::ExecutionFailed { .. } => "execution_failed",
                ExecutionEvent::ExecutionCancelled { .. } => "execution_cancelled",
                ExecutionEvent::ExecutionTimedOut { .. } => "execution_timed_out",
                ExecutionEvent::ConsoleOutput { .. } => "console_output",
                ExecutionEvent::LlmInteraction { .. } => "llm_interaction",
                ExecutionEvent::LlmCallFailed { .. } => "llm_call_failed",
                ExecutionEvent::ToolDispatched { .. } => "tool_dispatched",
                ExecutionEvent::ToolDispatchEnded { .. } => "tool_dispatch_ended",
                ExecutionEvent::InstanceSpawned { .. } => "instance_spawned",
                ExecutionEvent::InstanceTerminated { .. } => "instance_terminated",
                ExecutionEvent::ChildExecutionSpawned { .. } => "child_execution_spawned",
                ExecutionEvent::ChildExecutionCompleted { .. } => "child_execution_completed",
                ExecutionEvent::Validation(validation) => match validation {
                    ValidationEvent::GradientValidationPerformed { .. } => {
                        "gradient_validation_performed"
                    }
                    ValidationEvent::MultiJudgeConsensus { .. } => "multi_judge_consensus",
                    ValidationEvent::JudgeFault { .. } => "judge_fault",
                },
                ExecutionEvent::OutputHandlerStarted { .. } => "output_handler_started",
                ExecutionEvent::OutputHandlerCompleted { .. } => "output_handler_completed",
                ExecutionEvent::OutputHandlerFailed { .. } => "output_handler_failed",
                ExecutionEvent::RepositoryPrepared { .. } => "repository_prepared",
                ExecutionEvent::RepositoryCommitted { .. } => "repository_committed",
                ExecutionEvent::RepositoryPushed { .. } => "repository_pushed",
                ExecutionEvent::RepositoryLanded { .. } => "repository_landed",
                ExecutionEvent::ContainerStepUsed { .. } => "container_step_used",
            },
            DomainEvent::Workflow(event) => match event {
                WorkflowEvent::WorkflowRegistered { .. } => "workflow_registered",
                WorkflowEvent::WorkflowExecutionStarted { .. } => "workflow_execution_started",
                WorkflowEvent::WorkflowStateEntered { .. } => "workflow_state_entered",
                WorkflowEvent::WorkflowHumanInputRequested { .. } => {
                    "workflow_human_input_requested"
                }
                WorkflowEvent::WorkflowStateExited { .. } => "workflow_state_exited",
                WorkflowEvent::WorkflowIterationStarted { .. } => "workflow_iteration_started",
                WorkflowEvent::WorkflowIterationCompleted { .. } => "workflow_iteration_completed",
                WorkflowEvent::WorkflowIterationFailed { .. } => "workflow_iteration_failed",
                WorkflowEvent::WorkflowExecutionCompleted { .. } => "workflow_execution_completed",
                WorkflowEvent::WorkflowExecutionFailed { .. } => "workflow_execution_failed",
                WorkflowEvent::WorkflowExecutionCancelled { .. } => "workflow_execution_cancelled",
                WorkflowEvent::SubworkflowTriggered { .. } => "subworkflow_triggered",
                WorkflowEvent::SubworkflowCompleted { .. } => "subworkflow_completed",
                WorkflowEvent::SubworkflowFailed { .. } => "subworkflow_failed",
                WorkflowEvent::WorkflowScopeChanged { .. } => "workflow_scope_changed",
                WorkflowEvent::IntentExecutionPipelineStarted { .. } => {
                    "intent_execution_pipeline_started"
                }
                WorkflowEvent::IntentExecutionPipelineCompleted { .. } => {
                    "intent_execution_pipeline_completed"
                }
                WorkflowEvent::IntentExecutionPipelineFailed { .. } => {
                    "intent_execution_pipeline_failed"
                }
                WorkflowEvent::WorkflowRemoved { .. } => "workflow_removed",
            },
            DomainEvent::Learning(event) => match event {
                LearningEvent::PatternDiscovered { .. } => "pattern_discovered",
                LearningEvent::PatternReinforced { .. } => "pattern_reinforced",
                LearningEvent::PatternDecayed { .. } => "pattern_decayed",
            },
            DomainEvent::Policy(event) => match event {
                PolicyEvent::PolicyViolationAttempted { .. } => "policy_violation_attempted",
                PolicyEvent::PolicyViolationBlocked { .. } => "policy_violation_blocked",
            },
            DomainEvent::Volume(event) => match event {
                VolumeEvent::VolumeCreated { .. } => "volume_created",
                VolumeEvent::VolumeAttached { .. } => "volume_attached",
                VolumeEvent::VolumeDetached { .. } => "volume_detached",
                VolumeEvent::VolumeDeleted { .. } => "volume_deleted",
                VolumeEvent::VolumeExpired { .. } => "volume_expired",
                VolumeEvent::VolumeMountFailed { .. } => "volume_mount_failed",
                VolumeEvent::VolumeQuotaExceeded { .. } => "volume_quota_exceeded",
                VolumeEvent::UserVolumeCreated { .. } => "user_volume_created",
                VolumeEvent::UserVolumeRenamed { .. } => "user_volume_renamed",
                VolumeEvent::UserVolumeDeleted { .. } => "user_volume_deleted",
                VolumeEvent::UserVolumeQuotaWarning { .. } => "user_volume_quota_warning",
            },
            DomainEvent::Storage(event) => match event {
                StorageEvent::FileOpened { .. } => "file_opened",
                StorageEvent::FileRead { .. } => "file_read",
                StorageEvent::FileWritten { .. } => "file_written",
                StorageEvent::FileClosed { .. } => "file_closed",
                StorageEvent::DirectoryListed { .. } => "directory_listed",
                StorageEvent::FileCreated { .. } => "file_created",
                StorageEvent::FileDeleted { .. } => "file_deleted",
                StorageEvent::PathTraversalBlocked { .. } => "path_traversal_blocked",
                StorageEvent::FilesystemPolicyViolation { .. } => "filesystem_policy_violation",
                StorageEvent::QuotaExceeded { .. } => "quota_exceeded",
                StorageEvent::UnauthorizedVolumeAccess { .. } => "unauthorized_volume_access",
            },
            DomainEvent::MCP(event) => match event {
                MCPToolEvent::InvocationRequested { .. } => "tool_invocation_requested",
                MCPToolEvent::InvocationCompleted { .. } => "tool_invocation_completed",
                MCPToolEvent::InvocationFailed { .. } => "tool_invocation_failed",
                MCPToolEvent::PolicyViolation { .. } => "tool_policy_violation",
                MCPToolEvent::ApprovalRequested { .. } => "tool_approval_requested",
                MCPToolEvent::ApprovalDecided { .. } => "tool_approval_decided",
            },
            DomainEvent::Seal(event) => match event {
                SealEvent::AttestationCompleted { .. } => "seal_attestation_completed",
                SealEvent::SessionCreated { .. } => "seal_session_created",
                SealEvent::SessionRevoked { .. } => "seal_session_revoked",
                SealEvent::PolicyViolationBlocked { .. } => "seal_policy_violation_blocked",
            },
            DomainEvent::Stimulus(event) => match event {
                StimulusEvent::StimulusReceived { .. } => "stimulus_received",
                StimulusEvent::StimulusClassified { .. } => "stimulus_classified",
                StimulusEvent::StimulusRejected { .. } => "stimulus_rejected",
                StimulusEvent::ClassificationFailed { .. } => "stimulus_classification_failed",
            },
            DomainEvent::ImageManagement(event) => match event {
                ImageManagementEvent::ImagePullStarted { .. } => "image_pull_started",
                ImageManagementEvent::ImagePullCompleted { .. } => "image_pull_completed",
                ImageManagementEvent::ImagePullFailed { .. } => "image_pull_failed",
            },
            DomainEvent::Iam(event) => match event {
                IamEvent::UserAuthenticated { .. } => "user_authenticated",
                IamEvent::TokenValidationFailed { .. } => "token_validation_failed",
                IamEvent::RealmRegistered { .. } => "realm_registered",
                IamEvent::TenantRealmProvisioned { .. } => "tenant_realm_provisioned",
                IamEvent::ServiceAccountProvisioned { .. } => "service_account_provisioned",
                IamEvent::ServiceAccountRevoked { .. } => "service_account_revoked",
                IamEvent::JwksCacheRefreshed { .. } => "jwks_cache_refreshed",
                IamEvent::JwksCacheRefreshFailed { .. } => "jwks_cache_refresh_failed",
                IamEvent::ApiKeyChanged { .. } => "api_key_changed",
                IamEvent::McpConnectionChanged { .. } => "mcp_connection_changed",
            },
            DomainEvent::Secrets(event) => match event {
                SecretEvent::SecretRetrieved { .. } => "secret_retrieved",
                SecretEvent::SecretWritten { .. } => "secret_written",
                SecretEvent::DynamicSecretGenerated { .. } => "dynamic_secret_generated",
                SecretEvent::LeaseRenewed { .. } => "lease_renewed",
                SecretEvent::LeaseRevoked { .. } => "lease_revoked",
                SecretEvent::SecretAccessDenied { .. } => "secret_access_denied",
            },
            DomainEvent::ContainerRun(event) => match event {
                ContainerRunEvent::ContainerRunStarted { .. } => "container_run_started",
                ContainerRunEvent::ContainerRunCompleted { .. } => "container_run_completed",
                ContainerRunEvent::ContainerRunFailed { .. } => "container_run_failed",
                ContainerRunEvent::ContainerRunOutput { .. } => "container_run_output",
                ContainerRunEvent::ParallelContainerRunAggregated { .. } => {
                    "parallel_container_run_aggregated"
                }
            },
            DomainEvent::Tenant(event) => match event {
                TenantEvent::TenantProvisioned { .. } => "tenant_provisioned",
                TenantEvent::TenantSuspended { .. } => "tenant_suspended",
                TenantEvent::TenantSoftDeleted { .. } => "tenant_soft_deleted",
                TenantEvent::AdminCrossTenantAccess { .. } => "admin_cross_tenant_access",
                TenantEvent::TenantQuotaExceeded { .. } => "tenant_quota_exceeded",
                TenantEvent::UserTenantProvisioned { .. } => "user_tenant_provisioned",
                TenantEvent::TenantHardDeleted { .. } => "tenant_hard_deleted",
                TenantEvent::TenantQuotaUpdated { .. } => "tenant_quota_updated",
            },
            DomainEvent::Cluster(event) => match event {
                ClusterEvent::NodeAttested { .. } => "node_attested",
                ClusterEvent::NodeRegistered { .. } => "node_registered",
                ClusterEvent::NodeDeregistered { .. } => "node_deregistered",
                ClusterEvent::NodeUnhealthy { .. } => "node_unhealthy",
                ClusterEvent::ExecutionForwarded { .. } => "execution_forwarded",
                ClusterEvent::ClusterConfigPushed { .. } => "cluster_config_pushed",
                ClusterEvent::EdgeEnrolled { .. } => "edge_enrolled",
                ClusterEvent::EdgeConnected { .. } => "edge_connected",
                ClusterEvent::EdgeDisconnected { .. } => "edge_disconnected",
                ClusterEvent::EdgeCommandDispatched { .. } => "edge_command_dispatched",
                ClusterEvent::EdgeRevoked { .. } => "edge_revoked",
                ClusterEvent::EdgeTagsChanged { .. } => "edge_tags_changed",
                ClusterEvent::EdgeGroupCreated { .. } => "edge_group_created",
                ClusterEvent::EdgeGroupUpdated { .. } => "edge_group_updated",
                ClusterEvent::EdgeGroupDeleted { .. } => "edge_group_deleted",
                ClusterEvent::FleetCommandStarted { .. } => "fleet_command_started",
                ClusterEvent::FleetCommandCompleted { .. } => "fleet_command_completed",
                ClusterEvent::FleetCommandCancelled { .. } => "fleet_command_cancelled",
            },
            DomainEvent::RateLimit(event) => match event {
                RateLimitEvent::Exceeded { .. } => "rate_limit_exceeded",
                RateLimitEvent::Warning { .. } => "rate_limit_warning",
            },
            DomainEvent::Swarm(event) => match event {
                SwarmEvent::SwarmCreated { .. } => "swarm_created",
                SwarmEvent::ChildSpawned { .. } => "swarm_child_spawned",
                SwarmEvent::SwarmDissolved { .. } => "swarm_dissolved",
                SwarmEvent::LockAcquired { .. } => "swarm_lock_acquired",
                SwarmEvent::LockReleased { .. } => "swarm_lock_released",
                SwarmEvent::MessageBroadcast { .. } => "swarm_message_broadcast",
            },
            DomainEvent::Credential(event) => match event {
                CredentialEvent::CredentialCreated { .. } => "credential_created",
                CredentialEvent::CredentialRevoked { .. } => "credential_revoked",
                CredentialEvent::CredentialRotated { .. } => "credential_rotated",
                CredentialEvent::CredentialGranted { .. } => "credential_granted",
                CredentialEvent::CredentialGrantRevoked { .. } => "credential_grant_revoked",
                CredentialEvent::CredentialAccessed { .. } => "credential_accessed",
                CredentialEvent::CredentialExpired { .. } => "credential_expired",
            },
            DomainEvent::GitRepo(event) => match event {
                GitRepoEvent::BindingCreated { .. } => "git_repo_binding_created",
                GitRepoEvent::CloneStarted { .. } => "git_repo_clone_started",
                GitRepoEvent::CloneCompleted { .. } => "git_repo_clone_completed",
                GitRepoEvent::CloneFailed { .. } => "git_repo_clone_failed",
                GitRepoEvent::RefreshStarted { .. } => "git_repo_refresh_started",
                GitRepoEvent::RefreshCompleted { .. } => "git_repo_refresh_completed",
                GitRepoEvent::RefreshFailed { .. } => "git_repo_refresh_failed",
                GitRepoEvent::WebhookReceived { .. } => "git_repo_webhook_received",
                GitRepoEvent::BindingDeleted { .. } => "git_repo_binding_deleted",
                GitRepoEvent::CommitMade { .. } => "git_repo_commit_made",
                GitRepoEvent::PushCompleted { .. } => "git_repo_push_completed",
            },
            DomainEvent::Canvas(event) => match event {
                CanvasEvent::SessionCreated { .. } => "canvas_session_created",
                CanvasEvent::FilesWrittenByAgent { .. } => "canvas_files_written_by_agent",
                CanvasEvent::GitCommitMade { .. } => "canvas_git_commit_made",
                CanvasEvent::GitPushed { .. } => "canvas_git_pushed",
                CanvasEvent::SessionTerminated { .. } => "canvas_session_terminated",
                CanvasEvent::WorkspaceVolumeOrphaned { .. } => "canvas_workspace_volume_orphaned",
            },
            DomainEvent::Script(event) => match event {
                ScriptEvent::Created { .. } => "script_created",
                ScriptEvent::Updated { .. } => "script_updated",
                ScriptEvent::Deleted { .. } => "script_deleted",
            },
            DomainEvent::Team(event) => match event {
                TeamEvent::TeamProvisioned { .. } => "team_provisioned",
                TeamEvent::InvitationSent { .. } => "team_invitation_sent",
                TeamEvent::InvitationAccepted { .. } => "team_invitation_accepted",
                TeamEvent::InvitationCancelled { .. } => "team_invitation_cancelled",
                TeamEvent::InvitationExpired { .. } => "team_invitation_expired",
                TeamEvent::MembershipRevoked { .. } => "team_membership_revoked",
                TeamEvent::MembershipRoleChanged { .. } => "team_membership_role_changed",
                TeamEvent::SeatCountChanged { .. } => "team_seat_count_changed",
                TeamEvent::StatusChanged { .. } => "team_status_changed",
                TeamEvent::OwnershipOffered { .. } => "team_ownership_offered",
                TeamEvent::OwnershipOfferClosed { .. } => "team_ownership_offer_closed",
                TeamEvent::OwnershipTransferred { .. } => "team_ownership_transferred",
                TeamEvent::TenantContextSwitched { .. } => "tenant_context_switched",
            },
            DomainEvent::Drift(event) => match event {
                DriftEvent::KeycloakUserMissing { .. } => "drift_keycloak_user_missing",
                DriftEvent::KeycloakRealmMissing { .. } => "drift_keycloak_realm_missing",
                DriftEvent::StripeCustomerMissing { .. } => "drift_stripe_customer_missing",
                DriftEvent::StripeSubscriptionMissing { .. } => "drift_stripe_subscription_missing",
                DriftEvent::OrphanSubscription { .. } => "drift_orphan_subscription",
                DriftEvent::DuplicateStripeCustomer { .. } => "drift_duplicate_stripe_customer",
                DriftEvent::TeamMembershipsSyncFailed { .. } => {
                    "drift_team_memberships_sync_failed"
                }
            },
            DomainEvent::Goal(event) => match event {
                GoalEvent::GoalEvaluated { .. } => "goal_evaluated",
                GoalEvent::GoalClosed { .. } => "goal_closed",
            },
            DomainEvent::Network(event) => match event {
                NetworkEvent::NetworkConnectionAllowed { .. } => "network_connection_allowed",
                NetworkEvent::NetworkConnectionDenied { .. } => "network_connection_denied",
                NetworkEvent::NetworkConnectionClosed { .. } => "network_connection_closed",
                NetworkEvent::NetworkDnsDenied { .. } => "network_dns_denied",
            },
        }
    }

    pub fn category(&self) -> &'static str {
        match self {
            DomainEvent::AgentLifecycle(_) => "agent_lifecycle",
            DomainEvent::Execution(_) => "execution",
            DomainEvent::Workflow(_) => "workflow",
            DomainEvent::Learning(_) => "learning",
            DomainEvent::Policy(_) => "policy",
            DomainEvent::Volume(_) => "volume",
            DomainEvent::Storage(_) => "storage",
            DomainEvent::MCP(_) => "mcp",
            DomainEvent::Seal(_) => "seal",
            DomainEvent::Stimulus(_) => "stimulus",
            DomainEvent::ImageManagement(_) => "image_management",
            DomainEvent::Iam(_) => "iam",
            DomainEvent::Secrets(_) => "secrets",
            DomainEvent::ContainerRun(_) => "container_run",
            DomainEvent::Tenant(_) => "tenant",
            DomainEvent::Cluster(_) => "cluster",
            DomainEvent::RateLimit(_) => "rate_limit",
            DomainEvent::Swarm(_) => "swarm",
            DomainEvent::Credential(_) => "credential",
            DomainEvent::GitRepo(_) => "git_repo",
            DomainEvent::Canvas(_) => "canvas",
            DomainEvent::Script(_) => "script",
            DomainEvent::Team(_) => "team",
            DomainEvent::Drift(_) => "drift",
            DomainEvent::Goal(_) => "goal",
            DomainEvent::Network(_) => "network",
        }
    }

    pub fn iteration_number(&self) -> Option<u8> {
        match self {
            DomainEvent::Execution(event) => match event {
                ExecutionEvent::IterationStarted {
                    iteration_number, ..
                }
                | ExecutionEvent::IterationCompleted {
                    iteration_number, ..
                }
                | ExecutionEvent::IterationFailed {
                    iteration_number, ..
                }
                | ExecutionEvent::RefinementApplied {
                    iteration_number, ..
                }
                | ExecutionEvent::ConsoleOutput {
                    iteration_number, ..
                }
                | ExecutionEvent::LlmInteraction {
                    iteration_number, ..
                }
                | ExecutionEvent::LlmCallFailed {
                    iteration_number, ..
                }
                | ExecutionEvent::ToolDispatched {
                    iteration_number, ..
                }
                | ExecutionEvent::ToolDispatchEnded {
                    iteration_number, ..
                }
                | ExecutionEvent::InstanceSpawned {
                    iteration_number, ..
                }
                | ExecutionEvent::InstanceTerminated {
                    iteration_number, ..
                } => Some(*iteration_number),
                ExecutionEvent::Validation(validation) => match validation {
                    ValidationEvent::GradientValidationPerformed {
                        iteration_number, ..
                    } => Some(*iteration_number),
                    ValidationEvent::MultiJudgeConsensus { .. }
                    | ValidationEvent::JudgeFault { .. } => None,
                },
                ExecutionEvent::ExecutionStarted { .. }
                | ExecutionEvent::ExecutionCompleted { .. }
                | ExecutionEvent::ExecutionFailed { .. }
                | ExecutionEvent::ExecutionCancelled { .. }
                | ExecutionEvent::ExecutionTimedOut { .. }
                | ExecutionEvent::ChildExecutionSpawned { .. }
                | ExecutionEvent::ChildExecutionCompleted { .. }
                | ExecutionEvent::OutputHandlerStarted { .. }
                | ExecutionEvent::OutputHandlerCompleted { .. }
                | ExecutionEvent::OutputHandlerFailed { .. }
                | ExecutionEvent::RepositoryPrepared { .. }
                | ExecutionEvent::RepositoryCommitted { .. }
                | ExecutionEvent::RepositoryPushed { .. }
                | ExecutionEvent::RepositoryLanded { .. }
                | ExecutionEvent::ContainerStepUsed { .. } => None,
            },
            DomainEvent::Workflow(WorkflowEvent::WorkflowIterationStarted {
                iteration_number,
                ..
            })
            | DomainEvent::Workflow(WorkflowEvent::WorkflowIterationCompleted {
                iteration_number,
                ..
            })
            | DomainEvent::Workflow(WorkflowEvent::WorkflowIterationFailed {
                iteration_number,
                ..
            }) => Some(*iteration_number),
            DomainEvent::Workflow(_) => None,
            _ => None,
        }
    }

    pub fn stage(&self) -> Option<&'static str> {
        match self {
            DomainEvent::AgentLifecycle(_) => Some("agent"),
            DomainEvent::Execution(event) => Some(match event {
                ExecutionEvent::ExecutionStarted { .. }
                | ExecutionEvent::ExecutionCompleted { .. }
                | ExecutionEvent::ExecutionFailed { .. }
                | ExecutionEvent::ExecutionCancelled { .. }
                | ExecutionEvent::ExecutionTimedOut { .. } => "execution",
                ExecutionEvent::IterationStarted { .. }
                | ExecutionEvent::IterationCompleted { .. }
                | ExecutionEvent::IterationFailed { .. }
                | ExecutionEvent::RefinementApplied { .. }
                | ExecutionEvent::Validation(_) => "iteration",
                ExecutionEvent::ConsoleOutput { .. } => "console",
                ExecutionEvent::LlmInteraction { .. } => "llm",
                ExecutionEvent::LlmCallFailed { .. } => "llm",
                ExecutionEvent::ToolDispatched { .. }
                | ExecutionEvent::ToolDispatchEnded { .. } => "tool",
                ExecutionEvent::InstanceSpawned { .. }
                | ExecutionEvent::InstanceTerminated { .. } => "runtime",
                ExecutionEvent::ChildExecutionSpawned { .. }
                | ExecutionEvent::ChildExecutionCompleted { .. } => "execution",
                ExecutionEvent::OutputHandlerStarted { .. }
                | ExecutionEvent::OutputHandlerCompleted { .. }
                | ExecutionEvent::OutputHandlerFailed { .. } => "output_handler",
                ExecutionEvent::RepositoryPrepared { .. }
                | ExecutionEvent::RepositoryCommitted { .. }
                | ExecutionEvent::RepositoryPushed { .. }
                | ExecutionEvent::RepositoryLanded { .. } => "repository",
                ExecutionEvent::ContainerStepUsed { .. } => "container",
            }),
            DomainEvent::Workflow(_) => Some("workflow"),
            DomainEvent::Learning(_) => Some("learning"),
            DomainEvent::Policy(_) | DomainEvent::Seal(_) => Some("security"),
            DomainEvent::Volume(_) | DomainEvent::Storage(_) => Some("storage"),
            DomainEvent::MCP(_) => Some("tooling"),
            DomainEvent::Stimulus(_) => Some("stimulus"),
            DomainEvent::ImageManagement(_) => Some("runtime"),
            DomainEvent::Iam(_) => Some("identity"),
            DomainEvent::Secrets(_) => Some("secrets"),
            DomainEvent::ContainerRun(_) => Some("container"),
            DomainEvent::Tenant(_) => Some("tenant"),
            DomainEvent::Cluster(_) => Some("cluster"),
            DomainEvent::RateLimit(_) => Some("rate_limit"),
            DomainEvent::Swarm(_) => Some("swarm"),
            DomainEvent::Credential(_) => Some("credential"),
            DomainEvent::GitRepo(_) => Some("git_repo"),
            DomainEvent::Canvas(_) => Some("canvas"),
            DomainEvent::Script(_) => Some("script"),
            DomainEvent::Team(_) => Some("team"),
            DomainEvent::Drift(_) => Some("drift"),
            DomainEvent::Goal(_) => Some("goal"),
            DomainEvent::Network(_) => Some("network"),
        }
    }
}

/// Where an event came from (AEGIS ADR-152 D3): the node and process that
/// published it, and its place in that process's sequence of relayed
/// events (one more each, from 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventOrigin {
    pub node_id: uuid::Uuid,
    pub incarnation: i64,
    pub seq: u64,
}

/// The categories the cluster event relay carries to every peer (ADR-152
/// D3): the ones a subscriber on another node acts on, such as SSE for
/// executions, workflows and canvas sessions, volume deregistration, and the
/// four team events on which every node's request-context cache forgets a
/// person's team access or tier (no other team event: `TenantContextSwitched`
/// is published on every team-context request), and a tenant's suspension and
/// deletion, on which it forgets that the tenant was open (no other tenant
/// event).
pub fn relayed_category(event: &DomainEvent) -> bool {
    matches!(
        event,
        DomainEvent::Execution(_)
            | DomainEvent::Workflow(_)
            | DomainEvent::Canvas(_)
            | DomainEvent::Volume(_)
            | DomainEvent::Tenant(
                TenantEvent::TenantSuspended { .. } | TenantEvent::TenantSoftDeleted { .. }
            )
            | DomainEvent::Team(
                TeamEvent::TeamProvisioned { .. }
                    | TeamEvent::InvitationAccepted { .. }
                    | TeamEvent::MembershipRevoked { .. }
                    | TeamEvent::StatusChanged { .. }
            )
    )
}

/// How many bytes of events the bus holds for receivers that have not read
/// them yet, over all events and receivers together. The ring counts events
/// and an event can be large, so a receiver that stopped reading would keep
/// as much as the ring has places for.
const HELD_BYTES: usize = 64 * 1024 * 1024;

/// One message on the local bus: the event, its origin when it belongs to a
/// relayed category on a clustered node, and whether it came from a peer.
/// Its copies share the one event.
#[derive(Clone)]
struct BusItem {
    held: Arc<HeldEvent>,
    origin: Option<EventOrigin>,
    relayed: bool,
}

/// An event on the ring. It is freed when its last receiver has read it, or
/// let go before that when the bus holds too many bytes.
struct HeldEvent {
    event: Mutex<Option<Arc<DomainEvent>>>,
    execution_id: Option<ExecutionId>,
    bytes: usize,
    total: Arc<AtomicUsize>,
}

impl HeldEvent {
    /// An event larger than `limit` is never held and never counted, so that
    /// it pushes out no other. Its receivers are told that they missed it.
    fn new(event: DomainEvent, limit: usize, total: Arc<AtomicUsize>) -> Self {
        let bytes = size_of_event(&event);
        let execution_id = event.execution_id();
        let event = (bytes <= limit).then(|| Arc::new(event));
        if event.is_some() {
            total.fetch_add(bytes, Ordering::SeqCst);
        }
        Self {
            execution_id,
            event: Mutex::new(event),
            bytes,
            total,
        }
    }

    /// The event, or `None` once it was let go.
    fn read(&self) -> Option<Arc<DomainEvent>> {
        self.event.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn let_go(&self) {
        let event = self.event.lock().unwrap_or_else(|e| e.into_inner()).take();
        if event.is_some() {
            self.total.fetch_sub(self.bytes, Ordering::SeqCst);
        }
    }
}

impl Drop for HeldEvent {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// The events on the ring, oldest first, and the bytes they hold together.
struct HeldEvents {
    limit: usize,
    total: Arc<AtomicUsize>,
    oldest_first: Mutex<VecDeque<Weak<HeldEvent>>>,
    /// How long `oldest_first` may be before the events already freed are
    /// taken out of it: twice the ring.
    places: usize,
}

/// What the parts of a JSON value take in memory beside their text: an
/// object, which has room for some entries from the start, a list, and each
/// further entry or element with its name and its text's allocations.
const OBJECT_BYTES: usize = 640;
const LIST_BYTES: usize = 128;
const ELEMENT_BYTES: usize = 96;
const NAME_BYTES: usize = 80;

/// About how much memory an event takes: the length of its JSON, which is
/// counted and not kept, with the weight of each part, and at least the size
/// of its type. The fields of an event count as parts too, so that a small
/// event counts for more than it takes and none for less.
fn size_of_event<T: Serialize>(event: &T) -> usize {
    struct Counted(usize);
    impl std::io::Write for Counted {
        fn write(&mut self, piece: &[u8]) -> std::io::Result<usize> {
            // The serialiser writes each of these signs as a piece of its own.
            let part = match piece {
                b"{" => OBJECT_BYTES,
                b"[" => LIST_BYTES,
                b"," => ELEMENT_BYTES,
                b":" => NAME_BYTES,
                _ => 0,
            };
            self.0 = self.0.saturating_add(piece.len() + part);
            Ok(piece.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counted = Counted(0);
    // An event that does not serialise counts as far as it got.
    let _ = serde_json::to_writer(&mut counted, event);
    counted.0.max(std::mem::size_of::<T>())
}

/// Event bus for publishing and subscribing to domain events.
///
/// ADR-152 D3: on a node that has joined a cluster, each event of a relayed
/// category this process publishes carries an [`EventOrigin`], and events
/// relayed from peers are republished here with theirs intact. Subscribers
/// declare a scope: [`EventBus::subscribe`] is origin-only (it never sees a
/// relayed copy, so a persister or indexer acts once per event); the
/// per-execution, per-workflow and per-agent receivers and
/// [`EventBus::subscribe_cluster_wide`] see every copy.
///
/// The broadcast is one ring shared by every subscriber: one that falls more
/// than its capacity behind misses events and is told so (`Lagged`), which
/// each subscriber survives. The events nobody has read to the end yet are
/// also limited in bytes, all together: past that the oldest are let go, and
/// a subscriber still to read them is told the same way. One that follows a
/// single run is told of that run's events only. A subscriber that may miss
/// none, the persister of a durable trail, uses
/// [`EventBus::subscribe_execution_trail`] or
/// [`EventBus::subscribe_storage_trail`] instead.
#[derive(Clone)]
pub struct EventBus {
    sender: Arc<broadcast::Sender<BusItem>>,
    held: Arc<HeldEvents>,
    process: Arc<std::sync::OnceLock<(uuid::Uuid, i64)>>,
    seq: Arc<std::sync::atomic::AtomicU64>,
    /// Raised when relayed events may have been missed (ADR-152 D3.5, D3.7):
    /// cluster-wide subscribers re-read the durable trail.
    resync: Arc<tokio::sync::watch::Sender<u64>>,
    /// The queues of [`EventBus::subscribe_execution_trail`].
    execution_trails: Arc<Trails<ExecutionEvent>>,
    /// The queues of [`EventBus::subscribe_storage_trail`].
    storage_trails: Arc<Trails<StorageEvent>>,
}

impl EventBus {
    /// Create a new event bus with specified channel capacity
    /// Capacity determines how many events can be buffered before dropping old ones
    /// Default: 1000 events
    pub fn new(capacity: usize) -> Self {
        Self::with_held_bytes(capacity, HELD_BYTES)
    }

    fn with_held_bytes(capacity: usize, limit: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self {
            sender: Arc::new(sender),
            held: Arc::new(HeldEvents {
                limit,
                total: Arc::new(AtomicUsize::new(0)),
                oldest_first: Mutex::new(VecDeque::new()),
                places: 2 * capacity.next_power_of_two(),
            }),
            process: Arc::new(std::sync::OnceLock::new()),
            seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            resync: Arc::new(tokio::sync::watch::channel(0).0),
            execution_trails: Arc::new(Trails::new(
                "execution",
                "aegis_event_bus_execution_trail_waiting",
            )),
            storage_trails: Arc::new(Trails::new(
                "storage",
                "aegis_event_bus_storage_trail_waiting",
            )),
        }
    }

    /// Create event bus with default capacity (1000)
    pub fn with_default_capacity() -> Self {
        Self::new(1000)
    }

    /// Publish an agent lifecycle event
    pub fn publish_agent_event(&self, event: AgentLifecycleEvent) {
        self.publish(DomainEvent::AgentLifecycle(event));
    }

    /// Publish an execution event
    pub fn publish_execution_event(&self, event: ExecutionEvent) {
        self.publish(DomainEvent::Execution(event));
    }

    /// Publish an execution event, then wait while too many bytes of its run
    /// are still to be written to the durable trail, for
    /// `TRAIL_WAIT_LIMIT` at most. The event is on the
    /// trail before the wait, so a caller that is cancelled loses none.
    pub async fn record_execution_event(&self, event: ExecutionEvent) {
        let event = DomainEvent::Execution(event);
        let run = event.execution_id();
        self.publish(event);
        if let Some(run) = run {
            self.execution_trails.room_for(run.0).await;
        }
    }

    /// Publish a workflow event
    pub fn publish_workflow_event(&self, event: WorkflowEvent) {
        // ADR-087 §Observability: record agent cache hit when the pipeline
        // reused an existing agent. Aggregated across all tenants — per-tenant
        // labels are forbidden on Prometheus metrics (audit 002, finding 4.26)
        // because they create unbounded cardinality and leak tenant IDs to
        // scrapers.
        if let WorkflowEvent::IntentExecutionPipelineCompleted {
            reused_existing_agent: true,
            ..
        } = &event
        {
            metrics::counter!("zaru_intent_pipeline_agent_cache_hits_total").increment(1);
        }
        self.publish(DomainEvent::Workflow(event));
    }

    /// Publish a learning event
    pub fn publish_learning_event(&self, event: LearningEvent) {
        self.publish(DomainEvent::Learning(event));
    }

    /// Publish a volume event
    pub fn publish_volume_event(&self, event: VolumeEvent) {
        self.publish(DomainEvent::Volume(event));
    }

    /// Publish a storage event (ADR-036)
    pub fn publish_storage_event(&self, event: StorageEvent) {
        self.publish(DomainEvent::Storage(event));
    }

    /// Publish a storage event, then wait as
    /// [`EventBus::record_execution_event`] does.
    pub async fn record_storage_event(&self, event: StorageEvent) {
        let run = event.raised_by();
        self.publish_storage_event(event);
        self.storage_trails.room_for(run).await;
    }

    /// Wait until every event on the durable trails is written, for `limit`
    /// at most: how many still were not. For a server that stops.
    pub async fn trails_written_within(&self, limit: std::time::Duration) -> usize {
        let written = async {
            self.execution_trails.written().await;
            self.storage_trails.written().await;
        };
        let _ = tokio::time::timeout(limit, written).await;
        self.execution_trails.unwritten() + self.storage_trails.unwritten()
    }

    /// Publish an MCP event (ADR-033/035)
    pub fn publish_mcp_event(&self, event: MCPToolEvent) {
        self.publish(DomainEvent::MCP(event));
    }

    /// Publish an SEAL session/security event (ADR-035)
    pub fn publish_seal_event(&self, event: SealEvent) {
        self.publish(DomainEvent::Seal(event));
    }

    /// Publish a stimulus ingestion/routing event (BC-8 ADR-021)
    pub fn publish_stimulus_event(&self, event: StimulusEvent) {
        self.publish(DomainEvent::Stimulus(event));
    }

    /// Publish a CI/CD container step event (ADR-050)
    pub fn publish_container_run_event(&self, event: ContainerRunEvent) {
        self.publish(DomainEvent::ContainerRun(event));
    }

    /// Publish a container image management event (BC-2 ADR-045)
    pub fn publish_image_event(&self, event: ImageManagementEvent) {
        self.publish(DomainEvent::ImageManagement(event));
    }

    /// Publish an IAM event (BC-13 ADR-041)
    pub fn publish_iam_event(&self, event: IamEvent) {
        self.publish(DomainEvent::Iam(event));
    }

    /// Publish a secrets management event (BC-11 ADR-034)
    pub fn publish_secret_event(&self, event: SecretEvent) {
        self.publish(DomainEvent::Secrets(event));
    }

    /// Publish a tenant lifecycle event (ADR-056)
    pub fn publish_tenant_event(&self, event: TenantEvent) {
        self.publish(DomainEvent::Tenant(event));
    }

    /// Publish a cluster topology/node lifecycle event (BC-16 ADR-059)
    pub fn publish_cluster_event(&self, event: ClusterEvent) {
        self.publish(DomainEvent::Cluster(event));
    }

    /// Publish a rate limit enforcement event (ADR-072)
    pub fn publish_rate_limit_event(&self, event: RateLimitEvent) {
        self.publish(DomainEvent::RateLimit(event));
    }

    /// Publish a swarm coordination event (BC-6 ADR-039)
    pub fn publish_swarm_event(&self, event: SwarmEvent) {
        self.publish(DomainEvent::Swarm(event));
    }

    /// Publish a credential binding lifecycle event (BC-11 ADR-078)
    pub fn publish_credential_event(&self, event: CredentialEvent) {
        self.publish(DomainEvent::Credential(event));
    }

    /// Publish a git repo binding lifecycle event (BC-7 ADR-081)
    pub fn publish_git_repo_event(&self, event: GitRepoEvent) {
        self.publish(DomainEvent::GitRepo(event));
    }

    /// Publish a Vibe-Code Canvas session lifecycle event (BC-7 ADR-106)
    pub fn publish_canvas_event(&self, event: CanvasEvent) {
        self.publish(DomainEvent::Canvas(event));
    }

    /// Publish a Script persistence lifecycle event (BC-7 ADR-110 §D7)
    /// Publish a team-tenancy event (ADR-111).
    pub fn publish_team_event(&self, event: TeamEvent) {
        self.publish(DomainEvent::Team(event));
    }

    pub fn publish_script_event(&self, event: ScriptEvent) {
        self.publish(DomainEvent::Script(event));
    }

    /// Publish a drift event — cached external ID discovered to be missing
    /// or stale at point of use (anti-fragility sweep).
    pub fn publish_drift_event(&self, event: DriftEvent) {
        self.publish(DomainEvent::Drift(event));
    }

    /// Publish a goal event (AEGIS ADR-131 D8).
    pub fn publish_goal_event(&self, event: GoalEvent) {
        self.publish(DomainEvent::Goal(event));
    }

    /// Publish an event of the network layer (AEGIS ADR-169 D11).
    pub fn publish_network_event(&self, event: NetworkEvent) {
        self.publish(DomainEvent::Network(event));
    }

    /// Name the process that publishes on this bus (ADR-152 D3), once it
    /// has joined the cluster. From then on its events of the relayed
    /// categories carry an origin. A second call changes nothing.
    pub fn set_origin(&self, node_id: uuid::Uuid, incarnation: i64) {
        let _ = self.process.set((node_id, incarnation));
    }

    /// Tell cluster-wide subscribers that relayed events may have been
    /// missed: a gap in an origin's sequence, a stream that ended, or a peer
    /// the relay cannot reach (ADR-152 D3.5, D3.7).
    pub fn request_resync(&self) {
        self.resync.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Changes whenever [`EventBus::request_resync`] is called after this
    /// call (the current value counts as seen).
    pub fn subscribe_resync_marked(&self) -> tokio::sync::watch::Receiver<u64> {
        let mut receiver = self.resync.subscribe();
        receiver.mark_unchanged();
        receiver
    }

    /// Republish an event a peer relayed (ADR-152 D3), its origin intact.
    /// Origin-only subscribers never see it.
    pub fn publish_relayed(&self, event: DomainEvent, origin: EventOrigin) {
        metrics::counter!("aegis_cluster_events_relayed_in_total", "event_type" => domain_event_type(&event))
            .increment(1);
        self.send(event, Some(origin), true);
    }

    /// Put an event on the ring, and let the oldest go while the bus holds
    /// more bytes than it may. `false` when nobody listens.
    fn send(&self, event: DomainEvent, origin: Option<EventOrigin>, relayed: bool) -> bool {
        if self.sender.receiver_count() == 0 {
            return false;
        }
        let (limit, total) = (self.held.limit, self.held.total.clone());
        let held = Arc::new(HeldEvent::new(event, limit, total));
        if held.bytes > limit {
            warn!(
                bytes = held.bytes,
                "An event is larger than the event bus may hold"
            );
        }
        // Kept until the event is on the ring, so that both have one order.
        let mut oldest_first = self
            .held
            .oldest_first
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        oldest_first.push_back(Arc::downgrade(&held));
        if oldest_first.len() > self.held.places {
            // One that was read may stand behind one that was not.
            oldest_first.retain(|held| held.strong_count() > 0);
        }
        while let Some(oldest) = oldest_first.front().map(Weak::upgrade) {
            if let Some(oldest) = oldest {
                if self.held.total.load(Ordering::SeqCst) <= self.held.limit {
                    break;
                }
                oldest.let_go();
                metrics::counter!("aegis_event_bus_events_let_go_total").increment(1);
            }
            oldest_first.pop_front();
        }
        metrics::gauge!("aegis_event_bus_held_bytes")
            .set(self.held.total.load(Ordering::SeqCst) as f64);
        self.sender
            .send(BusItem {
                held,
                origin,
                relayed,
            })
            .is_ok()
    }

    /// Publish a domain event to all subscribers
    fn publish(&self, event: DomainEvent) {
        let event_type = domain_event_type(&event);
        metrics::counter!("aegis_event_bus_published_total", "event_type" => event_type)
            .increment(1);
        // Before the broadcast and apart from it: no lag there loses a row.
        match (&event, event.execution_id()) {
            (DomainEvent::Execution(recorded), Some(run)) => {
                self.execution_trails.put(run.0, recorded);
            }
            (DomainEvent::Storage(recorded), _) => {
                self.storage_trails.put(recorded.raised_by(), recorded);
            }
            _ => {}
        }
        let origin = match self.process.get() {
            Some(&(node_id, incarnation)) if relayed_category(&event) => Some(EventOrigin {
                node_id,
                incarnation,
                seq: self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
            }),
            _ => None,
        };
        if !self.send(event, origin, false) {
            metrics::counter!(
                "aegis_event_bus_delivery_failures_total",
                "reason" => "no_receivers"
            )
            .increment(1);
        }
    }

    /// Every [`ExecutionEvent`] this process publishes from this call on,
    /// none missed however far the receiver falls behind: they wait in a
    /// queue of its own, not in the broadcast ring. The runs take turns, and
    /// each run's events keep their order. The queue refuses none: a run that
    /// has much on it waits a while instead, in
    /// [`EventBus::record_execution_event`]. Never a copy relayed from a
    /// peer. For the persister of the durable trail (ADR-030, ADR-152 D3); a
    /// view of live events uses [`EventBus::subscribe`].
    pub fn subscribe_execution_trail(&self) -> TrailReceiver<ExecutionEvent> {
        self.execution_trails.subscribe()
    }

    /// Every [`StorageEvent`] this process publishes from this call on, as
    /// [`EventBus::subscribe_execution_trail`] gives the execution events.
    pub fn subscribe_storage_trail(&self) -> TrailReceiver<StorageEvent> {
        self.storage_trails.subscribe()
    }

    /// Subscribe to all domain events
    /// Returns a receiver that can be used to listen for events
    pub fn subscribe(&self) -> EventReceiver {
        EventReceiver {
            reader: self.reader("all").of_this_process(),
            cluster_wide: false,
        }
    }

    /// Subscribe to every domain event, those relayed from peers included
    /// (ADR-152 D3: a cluster-wide subscriber).
    pub fn subscribe_cluster_wide(&self) -> EventReceiver {
        EventReceiver {
            reader: self.reader("all"),
            cluster_wide: true,
        }
    }

    /// The events this process originates in the relayed categories, each
    /// with its origin (ADR-152 D3): what the relay streams to peers.
    pub fn subscribe_origin(&self) -> OriginEventReceiver {
        OriginEventReceiver {
            reader: self.reader("origin").of_this_process(),
        }
    }

    /// Subscribe and filter for specific execution ID
    /// Useful for streaming logs for a single execution
    pub fn subscribe_execution(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ExecutionEventReceiver {
        ExecutionEventReceiver {
            reader: self.reader("filtered").of_execution(execution_id),
            execution_id,
        }
    }

    /// Subscribe and filter for any domain event correlated to a specific execution ID.
    pub fn subscribe_execution_domain(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> ExecutionDomainEventReceiver {
        ExecutionDomainEventReceiver {
            reader: self.reader("filtered").of_execution(execution_id),
            execution_id,
        }
    }

    /// Subscribe to `WorkflowEvent`s scoped to a specific workflow execution.
    ///
    /// The receiver will only yield events whose `execution_id` matches `id`.
    pub fn subscribe_workflow_execution(
        &self,
        id: crate::domain::execution::ExecutionId,
    ) -> WorkflowEventReceiver {
        WorkflowEventReceiver {
            reader: self.reader("workflow").of_execution(id),
            execution_id: id,
        }
    }

    /// Subscribe and filter for specific agent ID
    pub fn subscribe_agent(&self, agent_id: crate::domain::agent::AgentId) -> AgentEventReceiver {
        AgentEventReceiver {
            reader: self.reader("filtered"),
            agent_id,
        }
    }

    fn reader(&self, name: &'static str) -> BusReader {
        BusReader {
            ring: self.sender.subscribe(),
            next: None,
            name,
            execution_id: None,
            relayed: true,
        }
    }

    /// Get the number of active subscribers
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// How many bytes of one run's events may wait on a trail before the run
/// waits for them to be written.
const TRAIL_BYTES_OF_ONE: usize = 4 * 1024 * 1024;

/// How many bytes may wait on a trail together. Past that every run waits
/// that has more than [`TRAIL_BYTES_LET_BY`] on it.
const TRAIL_BYTES: usize = 64 * 1024 * 1024;
const TRAIL_BYTES_LET_BY: usize = 64 * 1024;

/// How long a run waits for its events to be written before it goes on: well
/// under the time after which a file operation is taken for stuck.
const TRAIL_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a persister waits for one row to be written before it gives the
/// row up and goes on with the next.
pub(crate) const TRAIL_WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Count and report an event that was not written to its durable trail.
pub(crate) fn event_not_recorded(trail: &'static str, run: uuid::Uuid, event: &str, reason: &str) {
    metrics::counter!("aegis_event_trail_rows_lost_total", "trail" => trail).increment(1);
    error!(
        trail,
        execution_id = %run,
        event,
        reason,
        "An event was not written to its durable trail"
    );
}

/// The trails of one kind of event, each read by one persister.
struct Trails<T> {
    name: &'static str,
    gauge: &'static str,
    trails: std::sync::RwLock<Vec<Arc<Trail<T>>>>,
}

impl<T> Trails<T> {
    fn new(name: &'static str, gauge: &'static str) -> Self {
        Self {
            name,
            gauge,
            trails: std::sync::RwLock::new(Vec::new()),
        }
    }

    fn all(&self) -> Vec<Arc<Trail<T>>> {
        let trails = self.trails.read().unwrap_or_else(|e| e.into_inner());
        trails.clone()
    }

    fn subscribe(&self) -> TrailReceiver<T> {
        let trail = Arc::new(Trail::new());
        let mut trails = self.trails.write().unwrap_or_else(|e| e.into_inner());
        trails.retain(|trail| !trail.state().receiver_gone);
        trails.push(trail.clone());
        TrailReceiver {
            trail,
            name: self.name,
            gauge: self.gauge,
        }
    }

    /// Wait until `run` may go on, for [`TRAIL_WAIT_LIMIT`] at most. Its event
    /// is on the trail already, so going on before that loses nothing.
    async fn room_for(&self, run: uuid::Uuid) {
        let room = async {
            for trail in self.all() {
                trail.room_for(run).await;
            }
        };
        if tokio::time::timeout(TRAIL_WAIT_LIMIT, room).await.is_err() {
            warn!(
                trail = self.name,
                execution_id = %run,
                "A run goes on with many of its events still to be written"
            );
        }
    }

    async fn written(&self) {
        for trail in self.all() {
            trail.written().await;
        }
    }

    fn unwritten(&self) -> usize {
        self.all().iter().map(|trail| trail.unwritten()).sum()
    }
}

impl<T: Clone + Serialize> Trails<T> {
    fn put(&self, run: uuid::Uuid, event: &T) {
        let trails = self.all();
        if trails.is_empty() {
            return;
        }
        let bytes = size_of_event(event);
        for trail in trails {
            if !trail.put(run, event.clone(), bytes) {
                event_not_recorded(self.name, run, "event", "nothing reads the trail any more");
            }
        }
    }
}

/// The bus is gone: a receiver reads what waits and then ends.
impl<T> Drop for Trails<T> {
    fn drop(&mut self) {
        for trail in self.all() {
            trail.state().bus_gone = true;
            trail.queued.notify_one();
        }
    }
}

/// A queue in which the runs take turns, one event each, so that a run with
/// many events delays itself and not the others.
struct Trail<T> {
    state: Mutex<TrailState<T>>,
    queued: Notify,
    taken: Notify,
}

struct TrailState<T> {
    of_one: HashMap<uuid::Uuid, WaitingEvents<T>>,
    /// Each run of `of_one` once, the next to be read first.
    turns: VecDeque<uuid::Uuid>,
    events: usize,
    bytes: usize,
    /// Whether the event taken last is still being written: until its
    /// receiver asks for the next.
    writing: bool,
    bus_gone: bool,
    receiver_gone: bool,
}

/// One run's events on a trail, each with its bytes, and those together.
struct WaitingEvents<T> {
    events: VecDeque<(T, usize)>,
    bytes: usize,
}

impl<T> Trail<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(TrailState {
                of_one: HashMap::new(),
                turns: VecDeque::new(),
                events: 0,
                bytes: 0,
                writing: false,
                bus_gone: false,
                receiver_gone: false,
            }),
            queued: Notify::new(),
            taken: Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TrailState<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `false` when nothing reads the trail any more.
    fn put(&self, run: uuid::Uuid, event: T, bytes: usize) -> bool {
        let mut guard = self.state();
        let state = &mut *guard;
        if state.receiver_gone {
            return false;
        }
        let waiting = state.of_one.entry(run).or_insert_with(|| {
            state.turns.push_back(run);
            WaitingEvents {
                events: VecDeque::new(),
                bytes: 0,
            }
        });
        waiting.events.push_back((event, bytes));
        waiting.bytes += bytes;
        state.events += 1;
        state.bytes += bytes;
        drop(guard);
        self.queued.notify_one();
        true
    }

    /// The first event of the run whose turn it is.
    fn take(&self) -> Option<T> {
        let mut guard = self.state();
        let state = &mut *guard;
        let Some(run) = state.turns.pop_front() else {
            state.writing = false;
            drop(guard);
            self.taken.notify_waiters();
            return None;
        };
        let waiting = state.of_one.get_mut(&run)?;
        let (event, bytes) = waiting.events.pop_front()?;
        waiting.bytes -= bytes;
        if waiting.events.is_empty() {
            state.of_one.remove(&run);
        } else {
            state.turns.push_back(run);
        }
        state.writing = true;
        state.events -= 1;
        state.bytes -= bytes;
        drop(guard);
        self.taken.notify_waiters();
        Some(event)
    }

    fn is_full_for(&self, run: uuid::Uuid) -> bool {
        let state = self.state();
        let own = state.of_one.get(&run).map_or(0, |waiting| waiting.bytes);
        own >= TRAIL_BYTES_OF_ONE || (state.bytes >= TRAIL_BYTES && own > TRAIL_BYTES_LET_BY)
    }

    async fn room_for(&self, run: uuid::Uuid) {
        loop {
            // Made before the look, so that no event taken after it is missed.
            let taken = self.taken.notified();
            if !self.is_full_for(run) {
                return;
            }
            taken.await;
        }
    }

    /// Wait until every event on the trail is written.
    async fn written(&self) {
        loop {
            // Made before the look, as in `room_for`.
            let taken = self.taken.notified();
            if self.unwritten() == 0 {
                return;
            }
            taken.await;
        }
    }

    fn unwritten(&self) -> usize {
        let state = self.state();
        state.events + usize::from(state.writing)
    }

    /// Nothing reads the trail any more: nobody waits for it. How many events
    /// were still to be read.
    fn receiver_is_gone(&self) -> usize {
        let mut guard = self.state();
        let state = &mut *guard;
        let unread = std::mem::take(&mut state.events);
        state.receiver_gone = true;
        state.writing = false;
        state.bytes = 0;
        state.of_one.clear();
        state.turns.clear();
        drop(guard);
        self.taken.notify_waiters();
        unread
    }
}

/// The receiver of [`EventBus::subscribe_execution_trail`] and
/// [`EventBus::subscribe_storage_trail`].
pub struct TrailReceiver<T> {
    trail: Arc<Trail<T>>,
    name: &'static str,
    gauge: &'static str,
}

impl<T> TrailReceiver<T> {
    /// The next event, or `None` once the bus is gone and the queue is empty.
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            // Read before the queue: what the bus put there last is not missed.
            let bus_gone = self.trail.state().bus_gone;
            if let Some(event) = self.trail.take() {
                metrics::gauge!(self.gauge).set(self.trail.state().events as f64);
                return Some(event);
            }
            if bus_gone {
                return None;
            }
            self.trail.queued.notified().await;
        }
    }
}

impl<T> Drop for TrailReceiver<T> {
    fn drop(&mut self) {
        let unread = self.trail.receiver_is_gone();
        if unread > 0 {
            metrics::counter!("aegis_event_trail_rows_lost_total", "trail" => self.name)
                .increment(unread as u64);
            error!(
                trail = %self.name,
                unread,
                "Nothing writes a durable trail any more, and events were still waiting"
            );
        }
    }
}

/// Counts what a broadcast receiver missed.
fn lagged(receiver: &'static str, missed: u64) -> EventBusError {
    warn!("Event receiver ({receiver}) lagged by {missed} events");
    metrics::gauge!("aegis_event_bus_subscriber_lag").set(missed as f64);
    metrics::counter!("aegis_event_bus_events_dropped_total", "receiver" => receiver)
        .increment(missed);
    EventBusError::Lagged(missed)
}

/// Reads the ring for every kind of receiver.
struct BusReader {
    ring: broadcast::Receiver<BusItem>,
    /// Taken from the ring while counting missed events, and still to read.
    next: Option<BusItem>,
    name: &'static str,
    /// The one run whose missed events the receiver is told of, if any.
    execution_id: Option<ExecutionId>,
    /// Whether it is told of missed events that came from a peer.
    relayed: bool,
}

/// An event read from the ring.
struct ReadItem {
    event: Arc<DomainEvent>,
    origin: Option<EventOrigin>,
    relayed: bool,
}

impl BusReader {
    fn of_execution(self, execution_id: ExecutionId) -> Self {
        Self {
            execution_id: Some(execution_id),
            ..self
        }
    }

    fn of_this_process(self) -> Self {
        Self {
            relayed: false,
            ..self
        }
    }

    async fn recv(&mut self) -> Result<ReadItem, EventBusError> {
        loop {
            let item = match self.next.take() {
                Some(item) => item,
                None => self.ring.recv().await.map_err(|e| match e {
                    broadcast::error::RecvError::Closed => EventBusError::Closed,
                    broadcast::error::RecvError::Lagged(n) => lagged(self.name, n),
                })?,
            };
            if let Some(read) = self.read(item) {
                return read;
            }
        }
    }

    fn try_recv(&mut self) -> Result<ReadItem, EventBusError> {
        loop {
            let item = match self.next.take() {
                Some(item) => item,
                None => self.ring.try_recv().map_err(|e| match e {
                    broadcast::error::TryRecvError::Empty => EventBusError::Empty,
                    broadcast::error::TryRecvError::Closed => EventBusError::Closed,
                    broadcast::error::TryRecvError::Lagged(n) => lagged(self.name, n),
                })?,
            };
            if let Some(read) = self.read(item) {
                return read;
            }
        }
    }

    /// The event of `item`. When it was let go, `Lagged` with the number of
    /// events missed in a row, or `None` when it does not concern this
    /// receiver.
    fn read(&mut self, item: BusItem) -> Option<Result<ReadItem, EventBusError>> {
        if let Some(event) = item.held.read() {
            return Some(Ok(ReadItem {
                event,
                origin: item.origin,
                relayed: item.relayed,
            }));
        }
        if !self.concerns(&item) {
            return None;
        }
        let mut missed = 1;
        loop {
            match self.ring.try_recv() {
                Ok(item) if item.held.read().is_some() => {
                    self.next = Some(item);
                    break;
                }
                Ok(item) => missed += u64::from(self.concerns(&item)),
                Err(broadcast::error::TryRecvError::Lagged(n)) => missed += n,
                Err(_) => break,
            }
        }
        Some(Err(lagged(self.name, missed)))
    }

    fn concerns(&self, item: &BusItem) -> bool {
        (self.relayed || !item.relayed)
            && (self.execution_id.is_none() || self.execution_id == item.held.execution_id)
    }
}

/// Receiver for all domain events
pub struct EventReceiver {
    reader: BusReader,
    cluster_wide: bool,
}

/// The relayed-category events this process originates (ADR-152 D3).
pub struct OriginEventReceiver {
    reader: BusReader,
}

impl OriginEventReceiver {
    /// The next one, with its origin. `Lagged` means events were missed:
    /// the relay closes its stream and the peer resynchronises.
    pub async fn recv(&mut self) -> Result<(EventOrigin, DomainEvent), EventBusError> {
        loop {
            let item = self.reader.recv().await?;
            if let (false, Some(origin)) = (item.relayed, item.origin) {
                return Ok((origin, Arc::unwrap_or_clone(item.event)));
            }
        }
    }
}

impl EventReceiver {
    /// Receive the next event (blocks until event is available)
    pub async fn recv(&mut self) -> Result<DomainEvent, EventBusError> {
        loop {
            let item = self.reader.recv().await?;
            if self.cluster_wide || !item.relayed {
                return Ok(Arc::unwrap_or_clone(item.event));
            }
        }
    }

    /// Try to receive an event without blocking
    pub fn try_recv(&mut self) -> Result<DomainEvent, EventBusError> {
        loop {
            let item = self.reader.try_recv()?;
            if self.cluster_wide || !item.relayed {
                return Ok(Arc::unwrap_or_clone(item.event));
            }
        }
    }
}

/// Receiver for execution-specific events (filtered)
pub struct ExecutionEventReceiver {
    reader: BusReader,
    execution_id: crate::domain::execution::ExecutionId,
}

/// Receiver for all domain events correlated to a specific execution.
pub struct ExecutionDomainEventReceiver {
    reader: BusReader,
    execution_id: crate::domain::execution::ExecutionId,
}

impl ExecutionDomainEventReceiver {
    pub async fn recv(&mut self) -> Result<DomainEvent, EventBusError> {
        loop {
            let event = self.reader.recv().await?.event;

            if event.execution_id() == Some(self.execution_id) {
                return Ok(Arc::unwrap_or_clone(event));
            }
        }
    }
}

impl ExecutionEventReceiver {
    /// Receive the next execution event for the specified execution ID
    /// Filters out events from other executions
    pub async fn recv(&mut self) -> Result<ExecutionEvent, EventBusError> {
        loop {
            let event = self.reader.recv().await?.event;

            // Filter for execution events matching our ID
            if let DomainEvent::Execution(exec_event) = event.as_ref() {
                if self.matches_execution(exec_event) {
                    return Ok(exec_event.clone());
                }
            }
            // Continue loop if event doesn't match
        }
    }

    fn matches_execution(&self, event: &ExecutionEvent) -> bool {
        match event {
            ExecutionEvent::ExecutionStarted { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::IterationStarted { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::IterationCompleted { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::IterationFailed { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::RefinementApplied { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ExecutionCompleted { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ExecutionFailed { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ExecutionCancelled { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ConsoleOutput { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::LlmInteraction { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::LlmCallFailed { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ToolDispatched { execution_id, .. }
            | ExecutionEvent::ToolDispatchEnded { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::InstanceSpawned { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::InstanceTerminated { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ExecutionTimedOut { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ChildExecutionSpawned { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::ChildExecutionCompleted { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::Validation(e) => match e {
                ValidationEvent::GradientValidationPerformed { execution_id, .. } => {
                    execution_id == &self.execution_id
                }
                ValidationEvent::MultiJudgeConsensus { execution_id, .. } => {
                    execution_id == &self.execution_id
                }
                ValidationEvent::JudgeFault { execution_id, .. } => {
                    execution_id == &self.execution_id
                }
            },
            ExecutionEvent::OutputHandlerStarted { execution_id, .. }
            | ExecutionEvent::OutputHandlerCompleted { execution_id, .. }
            | ExecutionEvent::OutputHandlerFailed { execution_id, .. } => {
                execution_id == &self.execution_id
            }
            ExecutionEvent::RepositoryPrepared { execution_id, .. }
            | ExecutionEvent::RepositoryCommitted { execution_id, .. }
            | ExecutionEvent::RepositoryPushed { execution_id, .. }
            | ExecutionEvent::RepositoryLanded { execution_id, .. }
            | ExecutionEvent::ContainerStepUsed { execution_id, .. } => {
                execution_id == &self.execution_id
            }
        }
    }
}

/// Filtered receiver for workflow-execution–scoped domain events.
pub struct WorkflowEventReceiver {
    reader: BusReader,
    execution_id: crate::domain::execution::ExecutionId,
}

impl WorkflowEventReceiver {
    /// Receive the next `WorkflowEvent` for the specified execution ID.
    /// Filters out events from other executions and non-workflow events.
    pub async fn recv(&mut self) -> Result<crate::domain::events::WorkflowEvent, EventBusError> {
        loop {
            let event = match self.reader.recv().await {
                Ok(item) => item.event,
                Err(EventBusError::Lagged(_)) => continue,
                Err(e) => return Err(e),
            };
            if let DomainEvent::Workflow(ev) = event.as_ref() {
                if self.matches_execution(ev) {
                    return Ok(ev.clone());
                }
            }
        }
    }

    fn matches_execution(&self, event: &crate::domain::events::WorkflowEvent) -> bool {
        use crate::domain::events::WorkflowEvent;
        match event {
            WorkflowEvent::WorkflowExecutionStarted { execution_id, .. }
            | WorkflowEvent::WorkflowStateEntered { execution_id, .. }
            | WorkflowEvent::WorkflowHumanInputRequested { execution_id, .. }
            | WorkflowEvent::WorkflowStateExited { execution_id, .. }
            | WorkflowEvent::WorkflowIterationStarted { execution_id, .. }
            | WorkflowEvent::WorkflowIterationCompleted { execution_id, .. }
            | WorkflowEvent::WorkflowIterationFailed { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
            | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. } => {
                *execution_id == self.execution_id
            }
            _ => false,
        }
    }
}

/// Receiver for agent-specific events (filtered)
pub struct AgentEventReceiver {
    reader: BusReader,
    agent_id: crate::domain::agent::AgentId,
}

impl AgentEventReceiver {
    /// Receive the next event for the specified agent ID
    pub async fn recv(&mut self) -> Result<DomainEvent, EventBusError> {
        loop {
            let event = self.reader.recv().await?.event;

            if self.matches_agent(&event) {
                return Ok(Arc::unwrap_or_clone(event));
            }
        }
    }

    fn matches_agent(&self, event: &DomainEvent) -> bool {
        match event {
            DomainEvent::AgentLifecycle(e) => match e {
                AgentLifecycleEvent::AgentDeployed { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentPaused { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentResumed { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentUpdated { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentRemoved { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentFailed { agent_id, .. } => agent_id == &self.agent_id,
                AgentLifecycleEvent::AgentScopeChanged { agent_id, .. } => {
                    agent_id == &self.agent_id
                }
            },
            DomainEvent::Execution(e) => match e {
                ExecutionEvent::ExecutionStarted { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::IterationStarted { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::IterationCompleted { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::IterationFailed { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::RefinementApplied { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ExecutionCompleted { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ExecutionFailed { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ExecutionCancelled { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ConsoleOutput { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::LlmInteraction { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::LlmCallFailed { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ToolDispatched { agent_id, .. }
                | ExecutionEvent::ToolDispatchEnded { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::InstanceSpawned { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::InstanceTerminated { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ExecutionTimedOut { agent_id, .. } => agent_id == &self.agent_id,
                ExecutionEvent::ChildExecutionSpawned { agent_id, .. } => {
                    agent_id == &self.agent_id
                }
                ExecutionEvent::ChildExecutionCompleted { agent_id, .. } => {
                    agent_id == &self.agent_id
                }
                ExecutionEvent::Validation(v) => match v {
                    ValidationEvent::GradientValidationPerformed { agent_id, .. } => {
                        agent_id == &self.agent_id
                    }
                    ValidationEvent::MultiJudgeConsensus { agent_id, .. } => {
                        agent_id == &self.agent_id
                    }
                    ValidationEvent::JudgeFault { .. } => false, // names the judge, not an agent id
                },
                ExecutionEvent::OutputHandlerStarted { .. }
                | ExecutionEvent::OutputHandlerCompleted { .. }
                | ExecutionEvent::OutputHandlerFailed { .. } => false, // not agent-scoped
                ExecutionEvent::RepositoryPrepared { agent_id, .. }
                | ExecutionEvent::RepositoryCommitted { agent_id, .. }
                | ExecutionEvent::RepositoryPushed { agent_id, .. } => agent_id == &self.agent_id,
                // The workflow interpreter's own steps: no agent's.
                ExecutionEvent::RepositoryLanded { .. }
                | ExecutionEvent::ContainerStepUsed { .. } => false,
            },
            DomainEvent::Learning(e) => match e {
                LearningEvent::PatternDiscovered { agent_id, .. } => agent_id == &self.agent_id,
                LearningEvent::PatternReinforced { agent_id, .. } => agent_id == &self.agent_id,
                LearningEvent::PatternDecayed { agent_id, .. } => agent_id == &self.agent_id,
            },
            DomainEvent::Workflow(_) => false, // Workflow events are system-wide, not per-agent
            DomainEvent::Policy(e) => match e {
                PolicyEvent::PolicyViolationAttempted { agent_id, .. } => {
                    agent_id == &self.agent_id
                }
                PolicyEvent::PolicyViolationBlocked { agent_id, .. } => agent_id == &self.agent_id,
            },
            DomainEvent::Volume(_) => false, // Not agent-filterable: carries execution_id, not agent_id
            DomainEvent::Storage(_) => false, // Not agent-filterable: carries execution_id, not agent_id
            DomainEvent::MCP(e) => match e {
                MCPToolEvent::InvocationRequested { agent_id, .. } => agent_id == &self.agent_id,
                MCPToolEvent::InvocationCompleted { agent_id, .. } => agent_id == &self.agent_id,
                MCPToolEvent::InvocationFailed { agent_id, .. } => agent_id == &self.agent_id,
                MCPToolEvent::PolicyViolation { agent_id, .. } => agent_id == &self.agent_id,
                MCPToolEvent::ApprovalRequested { agent_id, .. }
                | MCPToolEvent::ApprovalDecided { agent_id, .. } => agent_id == &self.agent_id,
            },
            DomainEvent::Seal(e) => match e {
                SealEvent::AttestationCompleted { agent_id, .. } => agent_id == &self.agent_id,
                SealEvent::SessionCreated { agent_id, .. } => agent_id == &self.agent_id,
                SealEvent::SessionRevoked { agent_id, .. } => agent_id == &self.agent_id,
                SealEvent::PolicyViolationBlocked { agent_id, .. } => agent_id == &self.agent_id,
            },
            DomainEvent::Stimulus(_) => false, // Stimulus events are system-wide, not per-agent
            DomainEvent::ImageManagement(_) => false, // Image management events are system-wide, not per-agent
            DomainEvent::Iam(_) => false,             // IAM events are system-wide, not per-agent
            DomainEvent::Secrets(_) => false, // Secrets events are system-wide, not per-agent
            DomainEvent::ContainerRun(_) => false, // ContainerRun events are keyed by execution_id, not agent_id
            DomainEvent::Tenant(_) => false,       // Tenant events are system-wide, not per-agent
            DomainEvent::Cluster(_) => false,      // Cluster events are system-wide, not per-agent
            DomainEvent::RateLimit(_) => false, // Rate limit events are system-wide, not per-agent
            DomainEvent::Swarm(_) => false,     // Swarm events are system-wide, not per-agent
            DomainEvent::Credential(e) => match e {
                // CredentialAccessed carries an agent_id — filter by it
                CredentialEvent::CredentialAccessed { agent_id, .. } => agent_id == &self.agent_id,
                // Remaining variants are tenant/binding lifecycle events with no agent_id
                CredentialEvent::CredentialCreated { .. }
                | CredentialEvent::CredentialRevoked { .. }
                | CredentialEvent::CredentialRotated { .. }
                | CredentialEvent::CredentialGranted { .. }
                | CredentialEvent::CredentialGrantRevoked { .. }
                | CredentialEvent::CredentialExpired { .. } => false,
            },
            DomainEvent::GitRepo(_) => false, // Git repo binding events are tenant-scoped, not per-agent
            DomainEvent::Canvas(_) => false, // Canvas session events are tenant-scoped, not per-agent
            DomainEvent::Script(_) => false, // Script persistence events are tenant-scoped, not per-agent
            DomainEvent::Team(_) => false,   // Team tenancy events are tenant-scoped, not per-agent
            DomainEvent::Drift(_) => false,  // Drift events are system-wide, not per-agent
            DomainEvent::Goal(_) => false,   // Goal events are per-user, not per-agent
            // Network events name their run, and no agent.
            DomainEvent::Network(_) => false,
        }
    }
}

/// Errors that can occur when receiving events
#[derive(Debug, thiserror::Error)]
pub enum EventBusError {
    #[error("Event bus is closed")]
    Closed,

    #[error("No events available")]
    Empty,

    #[error("Receiver lagged by {0} events (events were dropped)")]
    Lagged(u64),
}

impl Default for EventBus {
    fn default() -> Self {
        Self::with_default_capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn failed(reason: &str) -> ExecutionEvent {
        ExecutionEvent::ExecutionFailed {
            execution_id: ExecutionId::new(),
            agent_id: AgentId::new(),
            reason: reason.to_string(),
            total_iterations: 1,
            failed_at: Utc::now(),
        }
    }

    /// zaru ITEM-1466: the trail's receiver misses nothing a ring of one
    /// event would have dropped, and takes no copy relayed from a peer, which
    /// the peer's own persister records.
    #[tokio::test]
    async fn the_execution_trail_misses_nothing_and_takes_no_relayed_copy() {
        let event_bus = EventBus::new(1);
        let mut trail = event_bus.subscribe_execution_trail();
        event_bus.publish_execution_event(failed("one"));
        event_bus.publish_relayed(
            DomainEvent::Execution(failed("relayed")),
            EventOrigin {
                node_id: uuid::Uuid::new_v4(),
                incarnation: 1,
                seq: 1,
            },
        );
        event_bus.publish_execution_event(failed("two"));
        event_bus.publish_execution_event(failed("three"));
        drop(event_bus);

        let mut reasons = Vec::new();
        while let Some(event) = trail.recv().await {
            if let ExecutionEvent::ExecutionFailed { reason, .. } = event {
                reasons.push(reason);
            }
        }
        assert_eq!(reasons, ["one", "two", "three"]);
    }

    fn failed_in(execution_id: ExecutionId, bytes: usize) -> ExecutionEvent {
        ExecutionEvent::ExecutionFailed {
            execution_id,
            agent_id: AgentId::new(),
            reason: "x".repeat(bytes),
            total_iterations: 1,
            failed_at: Utc::now(),
        }
    }

    fn held_by(event_bus: &EventBus) -> usize {
        event_bus.held.total.load(Ordering::SeqCst)
    }

    /// A receiver that stopped reading keeps no more bytes than the bus may
    /// hold: it misses the oldest events and is told how many, once.
    #[tokio::test]
    async fn a_receiver_that_stopped_reading_misses_the_oldest_and_is_told() {
        let event_bus = EventBus::with_held_bytes(64, 1_000_000);
        let run = ExecutionId::new();
        let mut receiver = event_bus.subscribe_execution(run);
        for _ in 0..8 {
            event_bus.publish_execution_event(failed_in(run, 250_000));
            assert!(held_by(&event_bus) <= 1_000_000);
        }

        let first = receiver.recv().await;
        assert!(
            matches!(first, Err(EventBusError::Lagged(5))),
            "expected five missed events, got {first:?}"
        );
        for _ in 0..3 {
            assert!(receiver.recv().await.is_ok());
        }
        assert_eq!(held_by(&event_bus), 0, "all were read, none is held");
    }

    fn written(execution_id: ExecutionId, bytes: u64) -> StorageEvent {
        StorageEvent::FileWritten {
            execution_id: Some(execution_id),
            workflow_execution_id: None,
            user_id: None,
            volume_id: crate::domain::volume::VolumeId::new(),
            path: "/notes.txt".to_string(),
            offset: 0,
            bytes_written: bytes,
            duration_ms: 1,
            written_at: Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        }
    }

    /// The storage trail's receiver misses nothing a ring of one event would
    /// have dropped.
    #[tokio::test]
    async fn the_storage_trail_misses_nothing() {
        let event_bus = EventBus::new(1);
        let mut trail = event_bus.subscribe_storage_trail();
        for bytes in 1..=3 {
            event_bus.publish_storage_event(written(ExecutionId::new(), bytes));
        }
        drop(event_bus);

        let mut sizes = Vec::new();
        while let Some(event) = trail.recv().await {
            if let StorageEvent::FileWritten { bytes_written, .. } = event {
                sizes.push(bytes_written);
            }
        }
        assert_eq!(sizes, [1, 2, 3]);
    }

    /// A run with much still to be written waits until it is, another run
    /// does not, and the event it waits after is on the trail already.
    #[tokio::test]
    async fn a_run_waits_for_its_own_events_to_be_written() {
        const SOON: std::time::Duration = std::time::Duration::from_millis(100);
        let event_bus = EventBus::new(16);
        let mut trail = event_bus.subscribe_execution_trail();
        let (large, small) = (ExecutionId::new(), ExecutionId::new());

        let recorded = event_bus.record_execution_event(failed_in(large, TRAIL_BYTES_OF_ONE));
        assert!(
            tokio::time::timeout(SOON, recorded).await.is_err(),
            "the run went on with its events still to be written"
        );
        let recorded = event_bus.record_execution_event(failed_in(small, 3));
        assert!(
            tokio::time::timeout(SOON, recorded).await.is_ok(),
            "another run waited too"
        );

        assert!(trail.recv().await.is_some());
        let recorded = event_bus.record_execution_event(failed_in(large, 3));
        assert!(
            tokio::time::timeout(SOON, recorded).await.is_ok(),
            "the run waited with its events written"
        );
        assert!(trail.recv().await.is_some());
        assert!(trail.recv().await.is_some());
    }

    /// Each run has its turn, and its own events keep their order.
    #[test]
    fn a_run_with_many_events_does_not_keep_another_from_its_turn() {
        let trail = Trail::new();
        let (many, one) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for event in 1..=3 {
            assert!(trail.put(many, event, 10));
        }
        assert!(trail.put(one, 4, 10));

        let taken: Vec<i32> = std::iter::from_fn(|| trail.take()).collect();
        assert_eq!(taken, [1, 4, 2, 3]);
        assert!(trail.state().of_one.is_empty());
        assert_eq!(trail.state().bytes, 0);
    }

    /// A server that stops waits for the rows still to be written, the one
    /// being written with them.
    #[tokio::test]
    async fn a_stopping_server_waits_until_the_trails_are_written() {
        const SOON: std::time::Duration = std::time::Duration::from_millis(100);
        let event_bus = EventBus::new(16);
        let mut trail = event_bus.subscribe_storage_trail();
        assert_eq!(event_bus.trails_written_within(SOON).await, 0);
        event_bus.publish_storage_event(written(ExecutionId::new(), 1));
        assert_eq!(event_bus.trails_written_within(SOON).await, 1);

        assert!(trail.recv().await.is_some());
        assert_eq!(event_bus.trails_written_within(SOON).await, 1);
        let next = tokio::spawn(async move { trail.recv().await });
        assert_eq!(event_bus.trails_written_within(SOON).await, 0);
        next.abort();
    }

    /// Nobody waits for a trail that nothing reads.
    #[tokio::test]
    async fn a_run_does_not_wait_for_a_receiver_that_is_gone() {
        let trail = Arc::new(Trail::new());
        let run = uuid::Uuid::new_v4();
        assert!(trail.put(run, 1, TRAIL_BYTES_OF_ONE));
        let waits = tokio::spawn({
            let trail = trail.clone();
            async move { trail.room_for(run).await }
        });
        tokio::task::yield_now().await;
        assert!(!waits.is_finished());

        assert_eq!(trail.receiver_is_gone(), 1, "one event was still to read");
        assert!(waits.await.is_ok());
        assert!(!trail.put(run, 2, 10));
    }

    /// With the trail full, the runs that filled it wait and one with little
    /// on it does not.
    #[test]
    fn a_full_trail_holds_up_the_runs_that_filled_it() {
        let trail = Trail::new();
        let each = TRAIL_BYTES_OF_ONE / 2;
        let large: Vec<uuid::Uuid> = (0..TRAIL_BYTES / each)
            .map(|_| uuid::Uuid::new_v4())
            .collect();
        for run in &large[1..] {
            trail.put(*run, 1, each);
        }
        assert!(!trail.is_full_for(large[1]));
        trail.put(large[0], 1, each);
        assert!(trail.is_full_for(large[1]));

        let small = uuid::Uuid::new_v4();
        trail.put(small, 1, 1_000);
        assert!(!trail.is_full_for(small));
    }

    /// A run does not wait without end for events that nothing writes: the
    /// file system it works in would be taken for stuck.
    #[tokio::test(start_paused = true)]
    async fn a_run_goes_on_after_a_while_with_its_events_still_to_be_written() {
        const LONG: std::time::Duration = std::time::Duration::from_secs(20);
        let event_bus = EventBus::new(16);
        let mut trail = event_bus.subscribe_execution_trail();
        let run = ExecutionId::new();
        for _ in 0..2 {
            let recorded = event_bus.record_execution_event(failed_in(run, TRAIL_BYTES_OF_ONE));
            assert!(
                tokio::time::timeout(LONG, recorded).await.is_ok(),
                "the run still waits"
            );
        }
        for _ in 0..2 {
            assert!(trail.recv().await.is_some(), "an event was lost");
        }
    }

    /// A receiver that keeps one event and reads no more does not keep the
    /// places of the events that came after it.
    #[tokio::test]
    async fn an_event_that_stays_unread_keeps_no_place_for_the_later_ones() {
        let event_bus = EventBus::with_held_bytes(16, 1_000_000);
        let mut receiver = event_bus.subscribe();
        for _ in 0..5 {
            event_bus.publish_execution_event(failed_in(ExecutionId::new(), 250_000));
        }
        // It has the third in its hand once it was told of the first two.
        let first = receiver.recv().await;
        assert!(
            matches!(first, Err(EventBusError::Lagged(2))),
            "expected two missed events, got {first:?}"
        );
        for _ in 0..1_000 {
            event_bus.publish_execution_event(failed("later"));
        }

        let places = event_bus.held.oldest_first.lock().unwrap().len();
        assert!(places <= 32, "{places} places for a ring of 16");
        assert!(receiver.recv().await.is_ok());
    }

    /// A value of many small parts takes far more memory than its JSON has
    /// bytes.
    #[test]
    fn the_parts_of_a_json_value_are_counted() {
        let objects = serde_json::Value::from(vec![serde_json::json!({"a": 1}); 1_000]);
        assert!(size_of_event(&objects) >= 600 * 1_000);
        let numbers = serde_json::Value::from(vec![1; 10_000]);
        assert!(size_of_event(&numbers) >= 32 * 10_000);
    }

    /// What one run's events push out is no gap in the events of another.
    #[tokio::test]
    async fn a_run_is_told_of_its_own_missed_events_only() {
        let event_bus = EventBus::with_held_bytes(64, 1_000_000);
        let (loud, quiet) = (ExecutionId::new(), ExecutionId::new());
        let mut receiver = event_bus.subscribe_execution(quiet);
        for _ in 0..8 {
            event_bus.publish_execution_event(failed_in(loud, 250_000));
        }
        event_bus.publish_execution_event(failed_in(quiet, 3));

        let received = receiver.recv().await;
        assert!(
            matches!(
                &received,
                Ok(ExecutionEvent::ExecutionFailed { reason, .. }) if reason == "xxx"
            ),
            "expected the quiet run's event, got {received:?}"
        );
    }

    /// An event larger than all the bus may hold is not held, and pushes out
    /// no other.
    #[tokio::test]
    async fn an_event_larger_than_the_limit_pushes_out_no_other() {
        let event_bus = EventBus::with_held_bytes(64, 1_000_000);
        let mut receiver = event_bus.subscribe();
        event_bus.publish_execution_event(failed("before"));
        event_bus.publish_execution_event(failed_in(ExecutionId::new(), 2_000_000));
        assert!(held_by(&event_bus) <= 1_000_000);

        assert!(receiver.recv().await.is_ok());
        let second = receiver.recv().await;
        assert!(
            matches!(second, Err(EventBusError::Lagged(1))),
            "expected one missed event, got {second:?}"
        );
    }

    #[tokio::test]
    async fn test_event_bus_publish_subscribe() {
        let event_bus = EventBus::new(10);
        let mut receiver = event_bus.subscribe();

        let agent_id = crate::domain::agent::AgentId::new();
        let event = AgentLifecycleEvent::AgentDeployed {
            agent_id,
            tenant_id: crate::domain::tenant::TenantId::consumer(),
            manifest: crate::domain::agent::AgentManifest {
                api_version: "100monkeys.ai/v1".to_string(),
                kind: "Agent".to_string(),
                metadata: crate::domain::agent::ManifestMetadata {
                    name: "test-agent".to_string(),
                    version: "1.0.0".to_string(),
                    description: None,
                    labels: std::collections::HashMap::new(),
                    annotations: std::collections::HashMap::new(),
                },
                spec: crate::domain::agent::AgentSpec {
                    runtime: crate::domain::agent::RuntimeConfig {
                        language: Some("python".to_string()),
                        version: Some("3.11".to_string()),
                        image: None,
                        image_pull_policy: crate::domain::agent::ImagePullPolicy::IfNotPresent,
                        isolation: "docker".to_string(),
                        model: "default".to_string(),
                        temperature: None,
                    },
                    task: None,
                    context: vec![],
                    contexts: Vec::new(),
                    execution: None,
                    security: None,
                    default_schedule: None,
                    tools: vec![],
                    env: std::collections::HashMap::new(),
                    volumes: vec![],
                    advanced: None,
                    input_schema: None,
                    security_context: None,
                    output_handler: None,
                    program: None,
                    profile: None,
                },
            },
            deployed_at: Utc::now(),
        };

        event_bus.publish_agent_event(event.clone());

        let received = receiver.recv().await.unwrap();
        assert!(
            matches!(
                received,
                DomainEvent::AgentLifecycle(AgentLifecycleEvent::AgentDeployed { .. })
            ),
            "Expected AgentDeployed event, got {received:?}"
        );
        let DomainEvent::AgentLifecycle(AgentLifecycleEvent::AgentDeployed {
            agent_id: id, ..
        }) = received
        else {
            return;
        };
        assert_eq!(id, agent_id);
    }

    #[tokio::test]
    async fn test_execution_event_filtering() {
        let event_bus = EventBus::new(10);
        let execution_id = crate::domain::execution::ExecutionId::new();
        let other_execution_id = crate::domain::execution::ExecutionId::new();
        let agent_id = crate::domain::agent::AgentId::new();

        let mut receiver = event_bus.subscribe_execution(execution_id);

        // Publish event for different execution (should be filtered out)
        event_bus.publish_execution_event(ExecutionEvent::ExecutionStarted {
            execution_id: other_execution_id,
            agent_id,
            started_at: Utc::now(),
            connections_dropped: Vec::new(),
        });

        // Publish event for our execution (should be received)
        event_bus.publish_execution_event(ExecutionEvent::ExecutionStarted {
            execution_id,
            agent_id,
            started_at: Utc::now(),
            connections_dropped: Vec::new(),
        });

        let received = receiver.recv().await.unwrap();
        assert!(
            matches!(received, ExecutionEvent::ExecutionStarted { .. }),
            "Expected ExecutionStarted event, got {received:?}"
        );
        let ExecutionEvent::ExecutionStarted {
            execution_id: id, ..
        } = received
        else {
            return;
        };
        assert_eq!(id, execution_id);
    }

    #[tokio::test]
    async fn test_multiple_subscribers() {
        let event_bus = EventBus::new(10);
        let mut receiver1 = event_bus.subscribe();
        let mut receiver2 = event_bus.subscribe();

        assert_eq!(event_bus.subscriber_count(), 2);

        let agent_id = crate::domain::agent::AgentId::new();
        event_bus.publish_agent_event(AgentLifecycleEvent::AgentPaused {
            agent_id,
            paused_at: Utc::now(),
        });

        // Both receivers should get the event
        let _ = receiver1.recv().await.unwrap();
        let _ = receiver2.recv().await.unwrap();
    }

    #[tokio::test]
    async fn test_execution_domain_receiver_includes_storage_events() {
        let event_bus = EventBus::new(10);
        let execution_id = crate::domain::execution::ExecutionId::new();
        let mut receiver = event_bus.subscribe_execution_domain(execution_id);

        event_bus.publish_storage_event(StorageEvent::FileOpened {
            execution_id: Some(execution_id),
            workflow_execution_id: None,
            volume_id: crate::domain::volume::VolumeId::new(),
            path: "/workspace/src/main.rs".to_string(),
            open_mode: "read".to_string(),
            opened_at: Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        });

        let received = receiver.recv().await.unwrap();
        match received {
            DomainEvent::Storage(StorageEvent::FileOpened {
                execution_id: id, ..
            }) => assert_eq!(id, Some(execution_id)),
            other => panic!("Expected storage event, got {other:?}"),
        }
    }

    #[test]
    fn test_domain_event_helpers_cover_validation_and_secrets() {
        let execution_id = crate::domain::execution::ExecutionId::new();
        let agent_id = crate::domain::agent::AgentId::new();

        let validation = DomainEvent::Execution(ExecutionEvent::Validation(
            ValidationEvent::GradientValidationPerformed {
                execution_id,
                agent_id,
                iteration_number: 2,
                score: 0.91,
                confidence: 0.82,
                validated_at: Utc::now(),
            },
        ));
        assert_eq!(validation.execution_id(), Some(execution_id));
        assert_eq!(validation.agent_id(), Some(agent_id));
        assert_eq!(validation.iteration_number(), Some(2));
        assert_eq!(
            validation.event_type_name(),
            "gradient_validation_performed"
        );
        assert_eq!(validation.category(), "execution");
        assert_eq!(validation.stage(), Some("iteration"));

        let secret = DomainEvent::Secrets(SecretEvent::SecretRetrieved {
            engine: "kv".to_string(),
            path: "secret/data/test".to_string(),
            access_context: crate::domain::secrets::AccessContext::for_execution(
                "orch-1",
                execution_id,
                agent_id,
            ),
            retrieved_at: Utc::now(),
        });
        assert_eq!(secret.execution_id(), Some(execution_id));
        assert_eq!(secret.agent_id(), Some(agent_id));
        assert_eq!(secret.category(), "secrets");
        assert_eq!(secret.stage(), Some("secrets"));
    }

    /// Regression: DomainEvent::Credential variants must be handled by AgentEventReceiver.
    ///
    /// Before the fix the match in `AgentEventReceiver::matches_agent` was non-exhaustive —
    /// the `Credential` variant was absent — causing compile error E0004. This test verifies
    /// the correct filtering semantics for every `CredentialEvent` variant:
    ///   - `CredentialAccessed` carries an `agent_id` and must be filtered by it.
    ///   - All other variants have no `agent_id` and must always return false.
    #[tokio::test]
    async fn test_agent_receiver_filters_credential_events() {
        use crate::domain::credential::{
            CredentialBindingId, CredentialGrantId, CredentialProvider, CredentialType, GrantTarget,
        };
        use crate::domain::tenant::TenantId;

        let agent_id = crate::domain::agent::AgentId::new();
        let other_agent_id = crate::domain::agent::AgentId::new();
        let event_bus = EventBus::new(32);
        let mut receiver = event_bus.subscribe_agent(agent_id);

        let binding_id = CredentialBindingId::new();
        let tenant_id = TenantId::from_string("test-tenant").unwrap();

        // Publish CredentialCreated (no agent_id) — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialCreated {
            binding_id,
            owner_user_id: "user-1".to_string(),
            tenant_id: tenant_id.clone(),
            provider: CredentialProvider::new("openai"),
            credential_type: CredentialType::Secret,
        });

        // Publish CredentialAccessed for a different agent — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialAccessed {
            binding_id,
            agent_id: other_agent_id,
            tenant_id: tenant_id.clone(),
        });

        // Publish CredentialRevoked (no agent_id) — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialRevoked {
            binding_id,
            tenant_id: tenant_id.clone(),
        });

        // Publish CredentialRotated (no agent_id) — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialRotated {
            binding_id,
            tenant_id: tenant_id.clone(),
        });

        let grant_id = CredentialGrantId::new();

        // Publish CredentialGranted (no agent_id) — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialGranted {
            binding_id,
            grant_id,
            target: GrantTarget::Agent {
                agent_id: other_agent_id,
            },
            granted_by: "user-1".to_string(),
        });

        // Publish CredentialGrantRevoked (no agent_id) — must be filtered out
        event_bus.publish_credential_event(CredentialEvent::CredentialGrantRevoked {
            binding_id,
            grant_id,
        });

        // Publish CredentialAccessed for our agent — must pass through
        event_bus.publish_credential_event(CredentialEvent::CredentialAccessed {
            binding_id,
            agent_id,
            tenant_id,
        });

        let received = receiver
            .recv()
            .await
            .expect("should receive credential event");
        match &received {
            DomainEvent::Credential(CredentialEvent::CredentialAccessed {
                agent_id: received_id,
                ..
            }) => assert_eq!(
                *received_id, agent_id,
                "received CredentialAccessed must be for the subscribed agent"
            ),
            other => panic!("expected CredentialAccessed, got {other:?}"),
        }
    }

    /// Regression: IntentExecutionPipelineCompleted must carry a non-empty tenant_id so that
    /// the zaru_intent_pipeline_agent_cache_hits_total metric label is meaningful rather than
    /// an empty string.
    #[test]
    fn test_intent_execution_pipeline_completed_has_tenant_id() {
        let execution_id = crate::domain::execution::ExecutionId::new();
        let tenant_id = crate::domain::tenant::TenantId::from_string("acme-corp").unwrap();

        let event = WorkflowEvent::IntentExecutionPipelineCompleted {
            pipeline_execution_id: execution_id,
            workflow_execution_id: execution_id,
            tenant_id: tenant_id.clone(),
            final_result: "done".to_string(),
            duration_ms: 500,
            reused_existing_agent: true,
            agent_similarity_score: Some(0.9),
            completed_at: Utc::now(),
        };

        let WorkflowEvent::IntentExecutionPipelineCompleted {
            tenant_id: extracted,
            reused_existing_agent,
            ..
        } = &event
        else {
            panic!("Wrong variant");
        };

        assert_eq!(extracted.as_str(), "acme-corp");
        assert!(
            !extracted.as_str().is_empty(),
            "tenant_id label must not be empty"
        );
        assert!(reused_existing_agent);
    }

    use crate::domain::team::{TeamEvent, TeamId, TeamInvitationId, TeamStatus};
    use crate::domain::tenancy::TenantTier;
    use crate::domain::tenant::TenantId;

    /// The team events a request-context cache acts on (ADR-152 D3).
    fn cache_invalidating_team_events() -> Vec<TeamEvent> {
        let team_id = TeamId::new();
        vec![
            TeamEvent::TeamProvisioned {
                team_id,
                tenant_id: TenantId::from_realm_slug("t-11111111-2222-3333-4444-555555555555")
                    .unwrap(),
                owner_user_id: "owner-sub".into(),
                tier: TenantTier::Business,
                provisioned_at: Utc::now(),
            },
            TeamEvent::InvitationAccepted {
                invitation_id: TeamInvitationId::new(),
                team_id,
                user_id: "member-sub".into(),
                accepted_at: Utc::now(),
            },
            TeamEvent::MembershipRevoked {
                team_id,
                user_id: "member-sub".into(),
                revoked_by: "owner-sub".into(),
                revoked_at: Utc::now(),
            },
            TeamEvent::StatusChanged {
                team_id,
                previous: TeamStatus::Active,
                current: TeamStatus::Suspended,
                changed_at: Utc::now(),
            },
        ]
    }

    #[test]
    fn the_team_events_a_request_cache_acts_on_are_relayed_and_no_other() {
        for event in cache_invalidating_team_events() {
            let name = format!("{event:?}");
            assert!(
                relayed_category(&DomainEvent::Team(event)),
                "{name} is not relayed, so a peer's cache keeps it for its TTL"
            );
        }
        let team_id = TeamId::new();
        let not_relayed = [
            TeamEvent::InvitationSent {
                invitation_id: TeamInvitationId::new(),
                team_id,
                invitee_email: "someone@example.com".into(),
                invited_by: "owner-sub".into(),
                sent_at: Utc::now(),
            },
            TeamEvent::TenantContextSwitched {
                caller_user_id: "member-sub".into(),
                from_tenant_id: TenantId::consumer(),
                to_tenant_id: TenantId::consumer(),
                via_header: "X-Tenant-Id".into(),
                switched_at: Utc::now(),
            },
            TeamEvent::SeatCountChanged {
                team_id,
                previous_count: 1,
                new_count: 2,
                changed_at: Utc::now(),
            },
        ];
        for event in not_relayed {
            let name = format!("{event:?}");
            assert!(
                !relayed_category(&DomainEvent::Team(event)),
                "{name} is relayed, though no peer acts on it"
            );
        }
    }

    /// Every node forgets a tenant's status when it is suspended or deleted;
    /// no other tenant event is relayed.
    #[test]
    fn a_tenants_suspension_and_deletion_are_relayed_and_no_other_tenant_event() {
        assert!(relayed_category(&DomainEvent::Tenant(
            TenantEvent::TenantSoftDeleted {
                tenant_slug: "acme".into(),
                deleted_at: Utc::now(),
            }
        )));
        assert!(relayed_category(&DomainEvent::Tenant(
            TenantEvent::TenantSuspended {
                tenant_slug: "acme".into(),
                reason: "operator".into(),
                suspended_at: Utc::now(),
            }
        )));
        assert!(!relayed_category(&DomainEvent::Tenant(
            TenantEvent::AdminCrossTenantAccess {
                admin_identity: "op-1".into(),
                target_tenant_id: TenantId::consumer(),
                accessed_at: Utc::now(),
            }
        )));
    }

    #[test]
    fn a_relayed_team_event_carries_ids_and_its_kind_only() {
        // The relay sends `serde_json::to_vec(&DomainEvent)`; these are the
        // only fields it may carry for a team event. A field added later
        // (a token, a secret, an email) fails here before it is relayed.
        let allowed = [
            "type",
            "kind",
            "team_id",
            "tenant_id",
            "owner_user_id",
            "tier",
            "provisioned_at",
            "invitation_id",
            "user_id",
            "accepted_at",
            "revoked_by",
            "revoked_at",
            "previous",
            "current",
            "changed_at",
        ];
        for event in cache_invalidating_team_events() {
            let bytes = serde_json::to_vec(&DomainEvent::Team(event)).unwrap();
            let text = String::from_utf8(bytes.clone()).unwrap().to_lowercase();
            for word in ["token", "secret", "email", "password"] {
                assert!(
                    !text.contains(word),
                    "a relayed team event carries {word:?}: {text}"
                );
            }
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let fields = value
                .as_object()
                .expect("a team event serialises as an object");
            for key in fields.keys() {
                assert!(
                    allowed.contains(&key.as_str()),
                    "a relayed team event carries the field {key:?}: {text}"
                );
            }
        }
    }
}

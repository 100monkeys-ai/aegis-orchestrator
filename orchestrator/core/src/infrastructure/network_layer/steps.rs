// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's steps on its step network (AEGIS ADR-169 D2, D5, D8).
//!
//! When a step is placed, its declared policy has its presets expanded and
//! is bounded by its run's context. That context is the one recorded on
//! the run's workflow execution, never one a request names. The step is
//! then given an address on the run's step network and bound to the
//! effective policy before its container starts.

use super::nal::ContainerBinding;
use super::run::RunNetworkLayer;
use crate::application::run_container_step::StepNetworks;
use crate::application::state_services::{ServiceNetworks, StatePeers};
use crate::domain::network_decision::{AnyPublicHostGrant, NetworkCeiling};
use crate::domain::network_event::NetworkEventContext;
use crate::domain::network_layer::RunNetworkKind;
use crate::domain::network_policy::{NetworkPolicy, PresetCatalog};
use crate::domain::runtime::RunEndpoint;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::info;

/// What a run's record says of its context (D2, Update of 2026-12-19).
#[async_trait::async_trait]
pub trait RunContexts: Send + Sync {
    /// The workflow and the security context of the workflow run `run`, as
    /// its record holds them.
    async fn context_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String>;
    /// Whether a row of `network_any_public_host_grants` pairs `context`
    /// with `workflow_id`.
    async fn any_public_host_grant(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String>;
}

/// [`StepNetworks`] over the node's run network layer.
pub struct RunStepNetworks {
    layer: Arc<RunNetworkLayer>,
    presets: PresetCatalog,
    /// Each configured context's ceiling, by name. A context the node does
    /// not configure admits no egress.
    ceilings: HashMap<String, NetworkCeiling>,
    contexts: Arc<dyn RunContexts>,
    /// Each running state's services: a step's peers (AEGIS ADR-169,
    /// Update of 2026-12-19, where a service is declared).
    peers: Arc<StatePeers>,
}

impl RunStepNetworks {
    /// The running states' services every step of theirs may reach.
    pub fn with_state_peers(mut self, peers: Arc<StatePeers>) -> Self {
        self.peers = peers;
        self
    }

    pub fn new(
        layer: Arc<RunNetworkLayer>,
        presets: PresetCatalog,
        ceilings: HashMap<String, NetworkCeiling>,
        contexts: Arc<dyn RunContexts>,
    ) -> Self {
        Self {
            layer,
            presets,
            ceilings,
            contexts,
            peers: Arc::new(StatePeers::new()),
        }
    }

    /// `declared` as the step runs under it: presets expanded, then bounded
    /// by the run's context.
    pub async fn effective(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        declared: &NetworkPolicy,
    ) -> Result<NetworkPolicy, String> {
        let (expanded, expansions) = declared.expand_presets(&self.presets)?;
        for expansion in &expansions {
            info!(run = %run, preset = %expansion.preset, hosts = ?expansion.hosts, "a step's preset is expanded");
        }
        if expanded.egress.is_empty() {
            return Ok(expanded);
        }
        let (workflow_id, context) = self.contexts.context_of(tenant_id, run).await?;
        let ceiling = self.ceilings.get(&context).cloned().unwrap_or_default();
        let granted = self
            .contexts
            .any_public_host_grant(&context, workflow_id)
            .await?;
        ceiling.bound(&context, granted, &expanded)
    }
}

#[async_trait::async_trait]
impl StepNetworks for RunStepNetworks {
    async fn place_step(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        let policy = self.effective(tenant_id, run, declared).await?;
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: "step".to_string(),
                workload_identity: None,
            },
            peers: self.peers.of(run, state),
        };
        let placement = self
            .layer
            .place(run, RunNetworkKind::Steps, binding)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn release_step(&self, run: uuid::Uuid, endpoint: &RunEndpoint) {
        self.layer.release(run, endpoint.address).await;
    }

    async fn place_build(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        // The state's policy, bounded by the run's context, as a step's
        // (AEGIS ADR-174 D5); a build has no services, so no peers.
        let policy = self.effective(tenant_id, run, declared).await?;
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: "image build".to_string(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let placement = self
            .layer
            .place_build(run, binding)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn release_build(&self, run: uuid::Uuid, _endpoint: &RunEndpoint) {
        self.layer.release_build(run).await;
    }
}

#[async_trait::async_trait]
impl ServiceNetworks for RunStepNetworks {
    async fn place_service(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
    ) -> Result<RunEndpoint, String> {
        // A service has no egress of its own unless it declares one (D6),
        // and what it declares is bounded by the run's context, as a step's.
        let declared = service
            .network
            .clone()
            .unwrap_or_else(NetworkPolicy::deny_all);
        let policy = self.effective(tenant_id, run, &declared).await?;
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: format!("service {}", service.name),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let placement = self
            .layer
            .place(run, RunNetworkKind::Services, binding)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn release_service(&self, run: uuid::Uuid, endpoint: &RunEndpoint) {
        self.layer.release(run, endpoint.address).await;
    }

    async fn accepts(&self, run: uuid::Uuid, address: std::net::SocketAddr) -> Result<(), String> {
        self.layer
            .probe(run, address)
            .await
            .map_err(|e| e.to_string())
    }
}

/// [`RunContexts`] read from the run's record and the grants table.
pub struct RecordRunContexts {
    executions: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
    /// The grants table; `None` on a node with no database, which holds no
    /// grant.
    grants: Option<sqlx::PgPool>,
}

impl RecordRunContexts {
    pub fn new(
        executions: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
        grants: Option<sqlx::PgPool>,
    ) -> Self {
        Self { executions, grants }
    }
}

#[async_trait::async_trait]
impl RunContexts for RecordRunContexts {
    async fn context_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, crate::domain::execution::ExecutionId(run))
            .await
            .map_err(|e| format!("the run's record could not be read: {e}"))?
            .ok_or_else(|| format!("workflow run {run} has no record"))?;
        Ok((execution.workflow_id.0, execution.security_context_name))
    }

    async fn any_public_host_grant(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String> {
        let Some(pool) = &self.grants else {
            return Ok(AnyPublicHostGrant::None);
        };
        let row = sqlx::query(
            "SELECT 1 FROM network_any_public_host_grants WHERE context_name = $1 AND workflow_id = $2",
        )
        .bind(context)
        .bind(workflow_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("the run's any_public_host grants could not be read: {e}"))?;
        Ok(match row {
            Some(_) => AnyPublicHostGrant::Granted,
            None => AnyPublicHostGrant::None,
        })
    }
}

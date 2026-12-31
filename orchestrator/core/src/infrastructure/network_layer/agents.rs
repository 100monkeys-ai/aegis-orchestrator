// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agents on their run's network (AEGIS ADR-169 D8, D9 and the Update of
//! 2026-12-23; zaru ITEM-905).
//!
//! An agent of a workflow run is placed on that run's step network, and a
//! child on its parent's. An agent that no workflow run started is placed on
//! a run network of its own, keyed by its execution id.
//!
//! What it may reach is its manifest's `spec.security.network`, within its
//! parents' and its workflow's `spec.network`, bounded by the context its
//! run is recorded under. The orchestrator's dispatch endpoint is reached
//! through the network layer whatever that policy says.

use super::nal::{ContainerBinding, DISPATCH_PORT};
use super::run::RunNetworkLayer;
use super::steps::RunContexts;
use crate::domain::agent::AgentId;
use crate::domain::execution::{Execution, ExecutionId, ExecutionStatus};
use crate::domain::network_decision::{AnyPublicHostGrant, NetworkCeiling};
use crate::domain::network_event::NetworkEventContext;
use crate::domain::network_policy::{NetworkPolicy, PresetCatalog};
use crate::domain::repository::{
    AgentRepository, ExecutionRepository, RepositoryError, WorkflowRepository,
};
use crate::domain::runtime::{AgentNetworks, AgentPlacement, RunEndpoint};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::WorkflowId;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// The longest an agent waits for an address on its run's step network.
const ADDRESS_WAIT: Duration = Duration::from_secs(300);

/// The run an agent belongs to.
struct AgentRun {
    id: uuid::Uuid,
    /// The context it is recorded under.
    context: String,
    /// Its workflow; `None` for a standalone agent execution.
    workflow_id: Option<uuid::Uuid>,
}

/// [`AgentNetworks`] over the node's run network layer.
pub struct RunAgentNetworks {
    layer: Arc<RunNetworkLayer>,
    presets: PresetCatalog,
    /// Each configured context's ceiling, by name. A context the node does
    /// not configure admits no egress.
    ceilings: HashMap<String, NetworkCeiling>,
    contexts: Arc<dyn RunContexts>,
    executions: Arc<dyn ExecutionRepository>,
    agents: Arc<dyn AgentRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    /// Standalone runs whose root has ended while a container of theirs is
    /// still placed; their networks go with the last one.
    ended: Mutex<HashSet<uuid::Uuid>>,
}

impl RunAgentNetworks {
    pub fn new(
        layer: Arc<RunNetworkLayer>,
        presets: PresetCatalog,
        ceilings: HashMap<String, NetworkCeiling>,
        contexts: Arc<dyn RunContexts>,
        executions: Arc<dyn ExecutionRepository>,
        agents: Arc<dyn AgentRepository>,
        workflows: Arc<dyn WorkflowRepository>,
    ) -> Self {
        Self {
            layer,
            presets,
            ceilings,
            contexts,
            executions,
            agents,
            workflows,
            ended: Mutex::new(HashSet::new()),
        }
    }

    /// The execution `id` and its parents, itself first and its root last.
    async fn lineage(&self, id: ExecutionId) -> Result<Vec<Execution>, String> {
        let unreadable = |e: RepositoryError| {
            format!("the agent's execution record could not be read: {e}")
        };
        let mut at = self
            .executions
            .find_by_id_unscoped(id)
            .await
            .map_err(unreadable)?
            .ok_or_else(|| format!("execution {} has no record", id.0))?;
        let tenant_id = at.tenant_id.clone();
        let mut lineage: Vec<Execution> = Vec::new();
        loop {
            let parent = at.hierarchy.parent_execution_id;
            lineage.push(at);
            let Some(parent) = parent else {
                return Ok(lineage);
            };
            if lineage.iter().any(|execution| execution.id == parent) {
                return Err(format!("execution {} is its own ancestor", parent.0));
            }
            at = self
                .executions
                .find_by_id_for_tenant(&tenant_id, parent)
                .await
                .map_err(unreadable)?
                .ok_or_else(|| {
                    format!(
                        "its parent execution {} has no record, so what bounds it is not known",
                        parent.0
                    )
                })?;
        }
    }

    /// The run of `lineage`: the workflow run nearest to the agent, else its
    /// root execution.
    async fn run_of(&self, lineage: &[Execution]) -> Result<AgentRun, String> {
        let workflow_run = lineage
            .iter()
            .find_map(|execution| execution.input.workflow_execution_id);
        if let Some(run) = workflow_run {
            let (workflow_id, context) = self
                .contexts
                .context_of(&lineage[0].tenant_id, run)
                .await?;
            return Ok(AgentRun {
                id: run,
                context,
                workflow_id: Some(workflow_id),
            });
        }
        let root = &lineage[lineage.len() - 1];
        Ok(AgentRun {
            id: root.id.0,
            context: root.security_context_name.clone(),
            workflow_id: None,
        })
    }

    fn expanded(&self, policy: &NetworkPolicy) -> Result<NetworkPolicy, String> {
        Ok(policy.expand_presets(&self.presets)?.0)
    }

    /// What the manifest of `agent_id` declares, its presets expanded.
    async fn declared(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<NetworkPolicy, String> {
        let agent = self
            .agents
            .find_by_id_visible(tenant_id, agent_id)
            .await
            .map_err(|e| format!("the agent's manifest could not be read: {e}"))?
            .ok_or_else(|| format!("agent {} has no record", agent_id.0))?;
        match &agent.manifest.spec.security {
            Some(security) => self.expanded(&security.network),
            None => Ok(NetworkPolicy::deny_all()),
        }
    }

    /// The policy the agent of `execution_id` runs under.
    pub async fn effective(&self, execution_id: ExecutionId) -> Result<NetworkPolicy, String> {
        let lineage = self.lineage(execution_id).await?;
        let run = self.run_of(&lineage).await?;
        self.policy_of(&lineage, &run).await
    }

    async fn policy_of(
        &self,
        lineage: &[Execution],
        run: &AgentRun,
    ) -> Result<NetworkPolicy, String> {
        let tenant_id = &lineage[0].tenant_id;
        let mut policy = self.declared(tenant_id, lineage[0].agent_id).await?;
        if let Some(rule) = policy.terminate_rule() {
            return Err(format!(
                "egress rule {rule} cannot be served: an agent is not given the run's CA, so it takes no tls: terminate rule"
            ));
        }
        for parent in &lineage[1..] {
            policy = policy.within(&self.declared(tenant_id, parent.agent_id).await?);
        }
        if let Some(workflow_id) = run.workflow_id {
            let workflow = self
                .workflows
                .find_by_id_visible(tenant_id, WorkflowId(workflow_id))
                .await
                .map_err(|e| format!("the run's workflow could not be read: {e}"))?
                .ok_or_else(|| format!("the workflow of run {} has no record", run.id))?;
            if let Some(network) = &workflow.spec.network {
                policy = policy.within(&self.expanded(network)?);
            }
        }
        if policy.egress.is_empty() {
            return Ok(policy);
        }
        // A grant names a workflow, so a standalone agent has none.
        let granted = match run.workflow_id {
            Some(workflow_id) => {
                self.contexts
                    .any_public_host_grant(&run.context, workflow_id)
                    .await?
            }
            None => AnyPublicHostGrant::None,
        };
        self.ceilings
            .get(&run.context)
            .cloned()
            .unwrap_or_default()
            .bound(&run.context, granted, &policy)
    }

    /// Execution `id` has ended. Where it is the root of a standalone run,
    /// the run's networks go, or go with its last container.
    pub async fn execution_ended(&self, id: ExecutionId) {
        if self.layer.has_run(id.0).await {
            self.ended.lock().insert(id.0);
            self.end_if_vacant(id.0).await;
        }
    }

    async fn end_if_vacant(&self, run: uuid::Uuid) {
        let ended = self.ended.lock().contains(&run);
        if ended && self.layer.vacant(run).await {
            self.layer.end_run(run).await;
            self.ended.lock().remove(&run);
        }
    }

    /// End the standalone runs whose end was not heard, by their execution's
    /// record. One with a container still placed ends with its last one.
    pub async fn sweep(&self) {
        for run in self.layer.held_runs().await {
            match self.executions.find_by_id_unscoped(ExecutionId(run)).await {
                Ok(Some(execution)) if has_ended(&execution) => {
                    self.ended.lock().insert(run);
                }
                // Still running, or a workflow's or a harness child's run,
                // which end their own.
                Ok(_) => {}
                Err(e) => {
                    warn!(run = %run, error = %e, "the record of a run with networks could not be read")
                }
            }
        }
        let ended: Vec<uuid::Uuid> = self.ended.lock().iter().copied().collect();
        for run in ended {
            self.end_if_vacant(run).await;
        }
    }
}

fn has_ended(execution: &Execution) -> bool {
    matches!(
        execution.status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    )
}

#[async_trait::async_trait]
impl AgentNetworks for RunAgentNetworks {
    async fn place_agent(&self, execution_id: ExecutionId) -> Result<AgentPlacement, String> {
        let lineage = self.lineage(execution_id).await?;
        let run = self.run_of(&lineage).await?;
        let policy = self.policy_of(&lineage, &run).await?;
        // A child that outlives its root would otherwise make networks
        // nothing ends.
        if run.workflow_id.is_none() && has_ended(&lineage[lineage.len() - 1]) {
            self.ended.lock().insert(run.id);
        }
        let no_proxy = policy.no_proxy();
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: lineage[0].tenant_id.as_str().to_string(),
                execution_id: run.id,
                state_name: None,
                container_role: format!("agent {}", execution_id.0),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let placement = self
            .layer
            .place_agent(run.id, binding, ADDRESS_WAIT)
            .await
            .map_err(|e| e.to_string())?;
        let proxy = placement.proxy_url();
        let no_proxy = format!("{no_proxy},{}", placement.nal_address);
        let env = [
            (
                "AEGIS_ORCHESTRATOR_URL",
                format!("http://{}:{DISPATCH_PORT}", placement.nal_address),
            ),
            ("HTTP_PROXY", proxy.clone()),
            ("HTTPS_PROXY", proxy.clone()),
            ("http_proxy", proxy.clone()),
            ("https_proxy", proxy),
            ("NO_PROXY", no_proxy.clone()),
            ("no_proxy", no_proxy),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
        Ok(AgentPlacement {
            run: run.id,
            endpoint: RunEndpoint {
                network: placement.network,
                address: placement.address,
                nal_address: placement.nal_address,
            },
            env,
        })
    }

    async fn release_agent(&self, placement: &AgentPlacement) {
        self.layer
            .release(placement.run, placement.endpoint.address)
            .await;
        self.end_if_vacant(placement.run).await;
    }
}

/// Where the network layer dials the orchestrator's own REST listener, bound
/// at `bind` (`spec.network.bind_address`) and `port`.
pub fn dispatch_address(bind: &str, port: u16) -> Result<SocketAddr, String> {
    let address = match bind.trim() {
        "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        text => text.parse::<IpAddr>().map_err(|_| {
            format!("spec.network.bind_address {bind:?} is not an IP address or localhost")
        })?,
    };
    let address = match address {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        address => address,
    };
    Ok(SocketAddr::new(address, port))
}

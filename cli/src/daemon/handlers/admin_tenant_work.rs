// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a suspended or deleted tenant has running, and how it is ended (AEGIS
//! ADR-073 §6). A run is ended, not held: nothing could go on with a held one.

use std::collections::HashSet;

use aegis_orchestrator_core::domain::events::TenantEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::tenant::TenantId;

use crate::daemon::handlers::executions::cancel_execution_ending_its_goal;
use crate::daemon::handlers::workflow_executions::cancel_workflow_ending_its_goal;
use crate::daemon::ports::TemporalGrpcRunControl;
use crate::daemon::state::AppState;

/// How many workflow runs are read at once.
const PAGE: usize = 500;

/// A run that is pending or running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum UnfinishedRun {
    Workflow(ExecutionId),
    Agent(ExecutionId),
}

/// What a suspension or a deletion does beside the registry.
#[async_trait::async_trait]
pub(crate) trait TenantWork: Send + Sync {
    /// Tell every node that the tenant is closed, so that none goes by a
    /// status it remembers.
    fn closed(&self, tenant: &TenantId, reason: &str);
    /// Tell every node that the tenant is deleted, likewise.
    fn deleted(&self, tenant: &TenantId);
    /// The tenant's unfinished runs, workflow runs first: one that is ended
    /// starts no more agents.
    async fn unfinished(&self, tenant: &TenantId) -> anyhow::Result<Vec<UnfinishedRun>>;
    /// Cancel `run` and close the goal it is bound to.
    async fn end(&self, tenant: &TenantId, run: UnfinishedRun) -> anyhow::Result<()>;
}

/// What became of a tenant's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EndedRuns {
    pub(crate) ended: usize,
    /// Those whose cancel failed and that are still unfinished.
    pub(crate) left: usize,
}

/// End every unfinished run of `tenant`. Each is asked once; the runs are
/// read again until none is new, since a start that was let through before
/// the tenant was closed may come on record only now.
pub(crate) async fn end_all(work: &dyn TenantWork, tenant: &TenantId) -> anyhow::Result<EndedRuns> {
    let mut asked = HashSet::new();
    let mut failed = HashSet::new();
    loop {
        let mut new = work.unfinished(tenant).await?;
        new.retain(|run| !asked.contains(run));
        if new.is_empty() {
            break;
        }
        for run in new {
            asked.insert(run);
            if let Err(e) = work.end(tenant, run).await {
                tracing::warn!(tenant_id = %tenant, ?run, error = %e, "a closed tenant's run could not be ended");
                failed.insert(run);
            }
        }
    }
    let left = if failed.is_empty() {
        0
    } else {
        // One that finished by itself meanwhile is not left.
        let still = work.unfinished(tenant).await?;
        still.iter().filter(|run| failed.contains(run)).count()
    };
    Ok(EndedRuns {
        ended: asked.len() - left,
        left,
    })
}

/// [`TenantWork`] over the daemon's own stores, engine and event bus.
pub(crate) struct DaemonTenantWork {
    pub(crate) state: AppState,
}

#[async_trait::async_trait]
impl TenantWork for DaemonTenantWork {
    fn closed(&self, tenant: &TenantId, reason: &str) {
        self.state.team_access.forget_tenant(tenant);
        self.state
            .event_bus
            .publish_tenant_event(TenantEvent::TenantSuspended {
                tenant_slug: tenant.as_str().to_string(),
                reason: reason.to_string(),
                suspended_at: chrono::Utc::now(),
            });
    }

    fn deleted(&self, tenant: &TenantId) {
        self.state.team_access.forget_tenant(tenant);
        self.state
            .event_bus
            .publish_tenant_event(TenantEvent::TenantSoftDeleted {
                tenant_slug: tenant.as_str().to_string(),
                deleted_at: chrono::Utc::now(),
            });
    }

    async fn unfinished(&self, tenant: &TenantId) -> anyhow::Result<Vec<UnfinishedRun>> {
        let mut runs = Vec::new();
        loop {
            let page = self
                .state
                .workflow_execution_repo
                .list_active(Some(tenant), None, PAGE, runs.len())
                .await?;
            let read = page.len();
            runs.extend(page.iter().map(|run| UnfinishedRun::Workflow(run.id)));
            if read < PAGE {
                break;
            }
        }
        let agents = self
            .state
            .execution_repo
            .unfinished_for_tenant(tenant)
            .await?;
        runs.extend(agents.into_iter().map(UnfinishedRun::Agent));
        Ok(runs)
    }

    async fn end(&self, tenant: &TenantId, run: UnfinishedRun) -> anyhow::Result<()> {
        let state = &self.state;
        let goals = state
            .tool_invocation_service
            .goal_service()
            .map(|goals| goals.as_ref());
        match run {
            UnfinishedRun::Workflow(id) => cancel_workflow_ending_its_goal(
                &TemporalGrpcRunControl {
                    config: &state.config,
                },
                &state.workflow_execution_repo,
                &state.event_bus,
                &state.run_agents,
                goals,
                tenant,
                id,
            )
            .await
            .map(|_| ()),
            UnfinishedRun::Agent(id) => {
                cancel_execution_ending_its_goal(
                    state.execution_service.as_ref(),
                    goals,
                    tenant,
                    id,
                )
                .await
            }
        }
        .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

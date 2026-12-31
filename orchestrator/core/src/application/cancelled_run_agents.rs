// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A cancelled workflow run's agents
//!
//! A workflow run ends as cancelled at once, while an agent one of its states
//! started may still be at work: above all the agent of a state's output
//! handler, which nobody else asks to stop. When a run's record reads
//! cancelled, every unfinished agent execution of it is cancelled here, by the
//! same way as any other cancel, so the runs below it are too.
//!
//! Each node hears every end (ADR-152 D3) and may ask; a second cancel changes
//! nothing. On one node a run's agents are cancelled in one pass at a time:
//! whoever asks during it waits for that pass.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};

use crate::application::execution::ExecutionService;
use crate::domain::events::WorkflowEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{ExecutionRepository, WorkflowExecutionRepository};
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError};

/// Cancels the agents of a workflow run that was cancelled.
#[async_trait]
pub trait RunAgentsCanceller: Send + Sync {
    /// Cancel every unfinished agent execution of the workflow run `run`.
    /// Returns how many were.
    async fn cancel_agents_of(&self, run: ExecutionId) -> usize;
}

/// The passes under way, by workflow run, each with how many agents it
/// cancelled once it is done.
type Passes = Arc<dashmap::DashMap<ExecutionId, Shared<BoxFuture<'static, usize>>>>;

pub struct CancelledRunAgents {
    agents: Arc<Agents>,
    passes: Passes,
}

/// What one pass over a workflow run's agents needs.
struct Agents {
    executions: Arc<dyn ExecutionService>,
    records: Arc<dyn ExecutionRepository>,
    runs: Arc<dyn WorkflowExecutionRepository>,
}

/// A pass's entry among [`Passes`], taken out when the pass ends, however it
/// ends.
struct PassEntry {
    passes: Passes,
    run: ExecutionId,
}

impl Drop for PassEntry {
    fn drop(&mut self) {
        self.passes.remove(&self.run);
    }
}

impl CancelledRunAgents {
    pub fn new(
        executions: Arc<dyn ExecutionService>,
        records: Arc<dyn ExecutionRepository>,
        runs: Arc<dyn WorkflowExecutionRepository>,
    ) -> Self {
        Self {
            agents: Arc::new(Agents {
                executions,
                records,
                runs,
            }),
            passes: Passes::default(),
        }
    }

    /// Cancel the agents of each workflow run that is cancelled, until the
    /// bus is closed.
    pub fn listen(self: Arc<Self>, event_bus: &EventBus) -> tokio::task::JoinHandle<()> {
        let mut events = event_bus.subscribe_cluster_wide();
        let this = self;
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCancelled {
                        execution_id,
                        ..
                    })) => {
                        // Apart, so a slow cancel keeps no later event waiting.
                        let this = this.clone();
                        tokio::spawn(async move { this.cancel_agents_of(execution_id).await });
                    }
                    Ok(_) | Err(EventBusError::Empty) => {}
                    Err(EventBusError::Lagged(missed)) => {
                        tracing::warn!(missed, "Events were missed; the agents of a workflow run cancelled meanwhile may go on");
                    }
                    Err(EventBusError::Closed) => return,
                }
            }
        })
    }
}

#[async_trait]
impl RunAgentsCanceller for CancelledRunAgents {
    /// The pass runs in a task of its own, on which the caller only waits.
    async fn cancel_agents_of(&self, run: ExecutionId) -> usize {
        // The entry is held until the pass is in it, so a pass that ends at
        // once finds it to take out.
        let pass = self
            .passes
            .entry(run)
            .or_insert_with(|| {
                let agents = self.agents.clone();
                let entry = PassEntry {
                    passes: self.passes.clone(),
                    run,
                };
                tokio::spawn(async move {
                    let _entry = entry;
                    agents.cancel_all_of(run).await
                })
                .map(|cancelled| cancelled.unwrap_or_default())
                .boxed()
                .shared()
            })
            .value()
            .clone();
        pass.await
    }
}

impl Agents {
    /// An agent started meanwhile reads the run's end itself, which is on
    /// record before it is told, and does not go to work.
    async fn cancel_all_of(&self, run: ExecutionId) -> usize {
        let tenant_id = match self.runs.find_tenant_id_by_execution(run).await {
            Ok(Some(tenant_id)) => tenant_id,
            Ok(None) => return 0,
            Err(e) => {
                tracing::warn!(workflow_execution_id = %run, error = %e, "The tenant of a cancelled workflow run could not be read; its agents may go on");
                return 0;
            }
        };
        let steps = match self
            .records
            .read_steps_of_workflow_execution_for_tenant(&tenant_id, run.0)
            .await
        {
            Ok(steps) => steps,
            Err(e) => {
                tracing::warn!(workflow_execution_id = %run, error = %e, "The agents of a cancelled workflow run could not be read and may go on");
                return 0;
            }
        };
        let mut cancelled = 0;
        for step in steps {
            let id = match step {
                Ok(step) if step.is_completed() => continue,
                Ok(step) => step.id,
                Err((id, e)) => {
                    tracing::warn!(workflow_execution_id = %run, execution_id = %id, error = %e, "An agent of a cancelled workflow run could not be read and may go on");
                    continue;
                }
            };
            match self
                .executions
                .cancel_execution_for_tenant(&tenant_id, id)
                .await
            {
                Ok(()) => cancelled += 1,
                Err(e) => {
                    tracing::warn!(workflow_execution_id = %run, execution_id = %id, error = %e, "An agent of a cancelled workflow run was not cancelled in full");
                }
            }
        }
        cancelled
    }
}

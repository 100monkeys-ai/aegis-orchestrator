// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The agents of a workflow run that was cancelled or has failed
//!
//! A workflow run ends as cancelled at once, while an agent one of its states
//! started may still be at work: above all the agent of a state's output
//! handler, which nobody else asks to stop. When a run's record reads
//! cancelled or failed, every unfinished agent execution of it is cancelled
//! here, by the same way as any other cancel, so the runs below it are too.
//!
//! Each node hears every end (ADR-152 D3) and may ask; a second cancel changes
//! nothing. On one node a run's agents are cancelled in one pass at a time:
//! whoever asks during it waits for that pass.
//!
//! An end can go unheard: events are delivered at most once, and a node can
//! stop between writing an end and telling it. [`LeftRunAgents`] therefore
//! finds the ended runs with an unfinished agent by their records.
//!
//! A run past its time limit is among the failed ones. No agent is meant to
//! outlive its failed run: a run fails once all its branches have ended,
//! and what may go on after it, a `fire_and_forget` child workflow
//! or an agent that an agent started by a tool, does not name it as its run.
//! One is left when the workflow engine ended the run, or when an agent of a
//! `ParallelAgents` state failed while the others were at work.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use futures::stream::StreamExt;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::application::execution::ExecutionService;
use crate::domain::events::WorkflowEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{ExecutionRepository, WorkflowExecutionRepository};
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError};

/// Cancels the agents of a workflow run that was cancelled or has failed.
#[async_trait]
pub trait RunAgentsCanceller: Send + Sync {
    /// Cancel every unfinished agent execution of the workflow run `run`.
    /// Returns how many were.
    async fn cancel_agents_of(&self, run: ExecutionId) -> usize;
}

/// How many runs one pass of [`LeftRunAgents`] asks for.
pub const RUNS_PER_PASS: usize = 50;

/// How many of them are cancelled at once.
const AT_ONCE: usize = 8;

/// How long a pass waits for one run's agents. Their cancel goes on by
/// itself.
const CANCELLED_WITHIN: Duration = Duration::from_secs(30);

/// The cancelled and failed workflow runs that have an unfinished agent on
/// record.
#[async_trait]
pub trait RunsWithAgentsLeft: Send + Sync {
    /// The first `limit` of them in the order of their ids, after `after`.
    async fn left(&self, after: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<Uuid>>;
}

/// Cancels the agents of the runs whose cancel nobody heard, and of those
/// that have failed.
pub struct LeftRunAgents {
    runs: Arc<dyn RunsWithAgentsLeft>,
    agents: Arc<dyn RunAgentsCanceller>,
    /// The last run the pass before asked for, while there may be more: runs
    /// whose agents cannot be cancelled keep no other waiting.
    after: Mutex<Option<Uuid>>,
}

impl LeftRunAgents {
    pub fn new(runs: Arc<dyn RunsWithAgentsLeft>, agents: Arc<dyn RunAgentsCanceller>) -> Self {
        Self {
            runs,
            agents,
            after: Mutex::default(),
        }
    }

    /// Ask for the next [`RUNS_PER_PASS`] runs. Two nodes that do so at once
    /// do no harm: a second cancel changes nothing.
    pub async fn pass(&self) {
        let after = *self.after.lock();
        let runs = match self.runs.left(after, RUNS_PER_PASS).await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(error = %e, "the ended workflow runs with an unfinished agent could not be read");
                return;
            }
        };
        let more = runs.len() == RUNS_PER_PASS;
        *self.after.lock() = runs.last().copied().filter(|_| more);
        futures::stream::iter(runs)
            .for_each_concurrent(AT_ONCE, |run| async move {
                let cancelled = self.agents.cancel_agents_of(ExecutionId(run));
                match tokio::time::timeout(CANCELLED_WITHIN, cancelled).await {
                    Ok(0) => {}
                    Ok(cancelled) => {
                        tracing::info!(workflow_execution_id = %run, cancelled, "a workflow run had ended with agents at work; they are cancelled");
                    }
                    Err(_) => {
                        tracing::warn!(workflow_execution_id = %run, "the agents of an ended workflow run are not all cancelled yet");
                    }
                }
            })
            .await;
    }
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

    /// Cancel the agents of each workflow run that is cancelled or fails,
    /// until the bus is closed.
    pub fn listen(self: Arc<Self>, event_bus: &EventBus) -> tokio::task::JoinHandle<()> {
        let mut events = event_bus.subscribe_cluster_wide();
        let this = self;
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(DomainEvent::Workflow(
                        WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. }
                        | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. },
                    )) => {
                        // Apart, so a slow cancel keeps no later event waiting.
                        let this = this.clone();
                        tokio::spawn(async move { this.cancel_agents_of(execution_id).await });
                    }
                    Ok(_) | Err(EventBusError::Empty) => {}
                    Err(EventBusError::Lagged(missed)) => {
                        tracing::warn!(missed, "Events were missed; the agents of a workflow run that ended meanwhile go on until the next pass");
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
    /// An agent started meanwhile in such a run reads the run's end itself,
    /// which is on record before it is told, and does not go to work.
    async fn cancel_all_of(&self, run: ExecutionId) -> usize {
        let tenant_id = match self.runs.find_tenant_id_by_execution(run).await {
            Ok(Some(tenant_id)) => tenant_id,
            Ok(None) => return 0,
            Err(e) => {
                tracing::warn!(workflow_execution_id = %run, error = %e, "The tenant of an ended workflow run could not be read; its agents may go on");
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
                tracing::warn!(workflow_execution_id = %run, error = %e, "The agents of an ended workflow run could not be read and may go on");
                return 0;
            }
        };
        let mut cancelled = 0;
        for step in steps {
            let id = match step {
                Ok(step) if step.is_completed() => continue,
                Ok(step) => step.id,
                Err((id, e)) => {
                    tracing::warn!(workflow_execution_id = %run, execution_id = %id, error = %e, "An agent of an ended workflow run could not be read and may go on");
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
                    tracing::warn!(workflow_execution_id = %run, execution_id = %id, error = %e, "An agent of an ended workflow run was not cancelled in full");
                }
            }
        }
        cancelled
    }
}

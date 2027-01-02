// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The runs below a run that failed
//!
//! A run can start others: its judge, its output handler's agent, and what
//! those start. When it fails or reaches its time limit, nobody waits for
//! their results any more, so they are cancelled, by the same way as the runs
//! below a cancelled one. That holds for whoever wrote the end: the run's
//! supervisor, the container reaper, the sweep past the deadline, a drain, or
//! the adoption of a dead node's runs. All of them tell it on the event bus.
//!
//! A run that completed is left out: what is below it goes on.
//!
//! Each node hears every end (ADR-152 D3) and may ask; a second cancel changes
//! nothing. What the start-up pass ended was told before anything listened, so
//! the daemon hands those runs on by [`RunsBelowFailed::cancel_below_each`].

use std::sync::Arc;

use futures::stream::StreamExt;

use crate::application::execution::ExecutionService;
use crate::domain::events::ExecutionEvent;
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::repository::ExecutionRepository;
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError};

/// Of how many runs the runs below are cancelled at once.
const AT_ONCE: usize = 8;

/// Cancels the runs below a run that failed.
pub struct RunsBelowFailed {
    executions: Arc<dyn ExecutionService>,
    records: Arc<dyn ExecutionRepository>,
}

impl RunsBelowFailed {
    pub fn new(
        executions: Arc<dyn ExecutionService>,
        records: Arc<dyn ExecutionRepository>,
    ) -> Self {
        Self {
            executions,
            records,
        }
    }

    /// Cancel the runs below each run that fails or reaches its time limit,
    /// until the bus is closed.
    pub fn listen(self: Arc<Self>, event_bus: &EventBus) -> tokio::task::JoinHandle<()> {
        let mut events = event_bus.subscribe_cluster_wide();
        let this = self;
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(DomainEvent::Execution(
                        ExecutionEvent::ExecutionFailed { execution_id, .. }
                        | ExecutionEvent::ExecutionTimedOut { execution_id, .. },
                    )) => {
                        // Apart, so a slow cancel keeps no later event waiting.
                        let this = this.clone();
                        tokio::spawn(async move { this.cancel_below(execution_id).await });
                    }
                    Ok(_) | Err(EventBusError::Empty) => {}
                    Err(EventBusError::Lagged(missed)) => {
                        tracing::warn!(missed, "Events were missed; the runs below a run that failed meanwhile may go on");
                    }
                    Err(EventBusError::Closed) => return,
                }
            }
        })
    }

    /// Cancel the runs below each of `ended`.
    pub async fn cancel_below_each(&self, ended: Vec<ExecutionId>) {
        futures::stream::iter(ended)
            .for_each_concurrent(AT_ONCE, |id| self.cancel_below(id))
            .await;
    }

    /// Cancel the runs below `id`, which has failed or was cancelled. Its own
    /// end stands: the cancel of a run that has ended reaches only what is
    /// below it. One that reads anything else is left alone.
    async fn cancel_below(&self, id: ExecutionId) {
        let run = match self.records.find_by_id_unscoped(id).await {
            Ok(Some(run)) => run,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(execution_id = %id, error = %e, "A failed run could not be read; the runs below it may go on");
                return;
            }
        };
        if !matches!(
            run.status,
            ExecutionStatus::Failed | ExecutionStatus::Cancelled
        ) {
            return;
        }
        if let Err(e) = self
            .executions
            .cancel_execution_for_tenant(&run.tenant_id, id)
            .await
        {
            tracing::warn!(execution_id = %id, error = %e, "The runs below a failed run were not all cancelled");
        }
    }
}

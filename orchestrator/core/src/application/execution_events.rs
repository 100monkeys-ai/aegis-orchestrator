// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The run events the temporal worker publishes (AEGIS ADR-170 D2)
//!
//! Each event names its run and the run's tenant. A run of another tenant,
//! or of no one, is refused (ADR-171 D3: a platform certificate names no
//! tenant). The event is claimed by its (execution, sequence) receipt,
//! applied by the [`TemporalEventListener`] within its deadline, and marked
//! applied; a repeat is answered as the first was, an event whose
//! predecessor is not applied yet is refused so the worker retries it, and
//! an event that fails to apply gives its sequence back. Only an event that is
//! wrong in itself is refused for good; any other failure may pass, so the
//! worker sends the event again. The end of a run is
//! never refused for an event missing before it: it is applied with the
//! missing events named on it (zaru ITEM-2062). A step's output
//! chunk is published on the event bus once (ADR-050 Update E5).

use std::sync::Arc;
use std::time::Duration;

use crate::application::subworkflow_runs::SubworkflowRefused;
use crate::domain::events::ContainerRunEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::execution_event_receipt::{Claim, ExecutionEventReceipts, OutputChunk};
use crate::domain::repository::WorkflowExecutionRepository;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::temporal_event_listener::{
    EventDeadlineExceeded, InvalidEvent, TemporalEventListener, TemporalEventPayload,
    EVENT_TYPE_SUBWORKFLOW_TRIGGERED, TEMPORAL_EVENT_DEADLINE,
};

/// How long a claim stands unapplied before another caller may take it
/// over: twice the listener's deadline, so a live apply always finishes or
/// gives its claim back first.
pub const CLAIM_STALE_AFTER: Duration = Duration::from_secs(TEMPORAL_EVENT_DEADLINE.as_secs() * 2);

/// What a publish did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    First,
    /// Applied by an earlier call: nothing changed.
    Repeated,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IntakeError {
    #[error("execution_id {0:?} is not a run id")]
    NotARunId(String),
    #[error("no run {0} is recorded")]
    UnknownExecution(ExecutionId),
    #[error("execution {execution} is not a run of tenant {tenant}")]
    NotTheTenants {
        execution: ExecutionId,
        tenant: String,
    },
    #[error("sequence {0} is not a sequence: they start at 1")]
    NotASequence(u64),
    #[error("event {sequence} is ahead of the sequence: event {} has not been applied", .sequence - 1)]
    Ahead { sequence: i64 },
    #[error("event {sequence} is being applied by another call")]
    InFlight { sequence: i64 },
    /// The event is wrong in itself: sent again, it is refused again.
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    DeadlineExceeded(String),
    /// The event, its claim or its receipt was not stored, or it was not
    /// applied for a reason core cannot tell: sent again, it may be applied.
    #[error("{0}")]
    Store(String),
}

pub struct ExecutionEventIntake {
    listener: Arc<TemporalEventListener>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    receipts: Arc<dyn ExecutionEventReceipts>,
    event_bus: Arc<EventBus>,
}

impl ExecutionEventIntake {
    pub fn new(
        listener: Arc<TemporalEventListener>,
        executions: Arc<dyn WorkflowExecutionRepository>,
        receipts: Arc<dyn ExecutionEventReceipts>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            listener,
            executions,
            receipts,
            event_bus,
        }
    }

    /// The run `execution_id` names, when it is a run of `tenant`.
    async fn run_of(&self, tenant: &str, execution_id: &str) -> Result<ExecutionId, IntakeError> {
        let execution = uuid::Uuid::parse_str(execution_id)
            .map(ExecutionId)
            .map_err(|_| IntakeError::NotARunId(execution_id.to_string()))?;
        let owner = self
            .executions
            .find_tenant_id_by_execution(execution)
            .await
            .map_err(|e| IntakeError::Store(e.to_string()))?
            .ok_or(IntakeError::UnknownExecution(execution))?;
        if owner.as_str() != tenant {
            return Err(IntakeError::NotTheTenants {
                execution,
                tenant: tenant.to_string(),
            });
        }
        Ok(execution)
    }

    /// Give the claim on an event that was not applied back.
    async fn give_back(&self, execution: ExecutionId, sequence: i64) {
        if let Err(release) = self.receipts.release(execution, sequence).await {
            tracing::error!(
                execution_id = %execution,
                sequence,
                error = %release,
                "an execution event's claim was not given back; it is taken over once stale"
            );
        }
    }

    /// Apply one event of a run of `tenant`, once.
    pub async fn publish(
        &self,
        tenant: &str,
        mut event: TemporalEventPayload,
    ) -> Result<Applied, IntakeError> {
        let execution = self.run_of(tenant, &event.execution_id).await?;
        let sequence = event.temporal_sequence_number;
        if sequence < 1 {
            return Err(IntakeError::NotASequence(sequence.max(0) as u64));
        }
        let ends_run = event.ends_run();
        let receipts = &self.receipts;
        let claim = if ends_run {
            receipts.claim_end(execution, sequence, CLAIM_STALE_AFTER)
        } else {
            receipts.claim(execution, sequence, CLAIM_STALE_AFTER)
        };
        match claim.await.map_err(|e| IntakeError::Store(e.to_string()))? {
            // A refused child run is counted as applied (below), so what is
            // asked again is answered from the records again, never let by.
            Claim::Applied if event.event_type == EVENT_TYPE_SUBWORKFLOW_TRIGGERED => {
                return match self.listener.record_subworkflow(&event).await {
                    Ok(()) => Ok(Applied::Repeated),
                    Err(e) if e.is::<SubworkflowRefused>() => {
                        Err(IntakeError::Refused(e.to_string()))
                    }
                    Err(e) => Err(IntakeError::Store(format!("{e:#}"))),
                };
            }
            Claim::Applied => return Ok(Applied::Repeated),
            Claim::InFlight => return Err(IntakeError::InFlight { sequence }),
            Claim::Ahead => return Err(IntakeError::Ahead { sequence }),
            Claim::Claimed => {}
        }
        if ends_run {
            match receipts.missing_before(execution, sequence).await {
                Ok(missing) => event.missing_events = missing,
                Err(e) => {
                    self.give_back(execution, sequence).await;
                    return Err(IntakeError::Store(e.to_string()));
                }
            }
            if !event.missing_events.is_empty() {
                tracing::warn!(
                    execution_id = %execution,
                    sequence,
                    missing = ?event.missing_events,
                    "a run's end is applied although events before it are missing"
                );
            }
        }
        let event_type = event.event_type.clone();
        match self
            .listener
            .handle_event_within(event, TEMPORAL_EVENT_DEADLINE)
            .await
        {
            Ok(_) => {
                self.receipts
                    .applied(execution, sequence)
                    .await
                    .map_err(|e| IntakeError::Store(e.to_string()))?;
                Ok(Applied::First)
            }
            // The run goes on without the child: it tells how it went with the
            // next sequence, which waits for this one to be applied.
            Err(e) if e.is::<SubworkflowRefused>() => {
                self.receipts
                    .applied(execution, sequence)
                    .await
                    .map_err(|e| IntakeError::Store(e.to_string()))?;
                tracing::warn!(execution_id = %execution, sequence, error = %e, "child run refused");
                Err(IntakeError::Refused(e.to_string()))
            }
            Err(e) => {
                self.give_back(execution, sequence).await;
                if e.downcast_ref::<EventDeadlineExceeded>().is_some() {
                    Err(IntakeError::DeadlineExceeded(e.to_string()))
                } else if e.downcast_ref::<InvalidEvent>().is_none() {
                    tracing::warn!(
                        %event_type,
                        execution_id = %execution,
                        sequence,
                        error = format!("{e:#}"),
                        "execution event not applied; the worker sends it again"
                    );
                    Err(IntakeError::Store(format!("{e:#}")))
                } else {
                    tracing::warn!(
                        %event_type,
                        execution_id = %execution,
                        sequence,
                        error = format!("{e:#}"),
                        "execution event refused"
                    );
                    Err(IntakeError::Refused(format!("{e:#}")))
                }
            }
        }
    }

    /// Publish one chunk of a running step's output of a run of `tenant`,
    /// once.
    pub async fn publish_output(
        &self,
        tenant: &str,
        execution_id: &str,
        chunk: OutputChunk,
    ) -> Result<Applied, IntakeError> {
        let execution = self.run_of(tenant, execution_id).await?;
        if !self
            .receipts
            .receive_output(execution, &chunk)
            .await
            .map_err(|e| IntakeError::Store(e.to_string()))?
        {
            return Ok(Applied::Repeated);
        }
        self.event_bus
            .publish_container_run_event(ContainerRunEvent::ContainerRunOutput {
                execution_id: execution,
                state_name: chunk.state_name,
                visit: chunk.visit,
                step_name: chunk.step_name,
                attempt: chunk.attempt,
                stream: chunk.stream.as_str().to_string(),
                sequence: chunk.sequence,
                data: chunk.data,
                received_at: chrono::Utc::now(),
            });
        Ok(Applied::First)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Execution Event Persister Application Service
//!
//! Subscribes to [`ExecutionEvent`]s on the in-process [`EventBus`] and
//! persists them to the [`WorkflowExecutionRepository`] so that
//! `aegis.task.logs` (and any other audit-trail consumer) returns the real
//! per-iteration event stream for executions that don't go through the
//! Temporal listener.
//!
//! Historically only the Temporal listener wrote to `execution_events`. The
//! Supervisor (`application::execution`) and dispatch gateway
//! (`cli::daemon::handlers::dispatch`) publish [`ExecutionEvent`]s on the bus
//! but never persisted them, so direct `aegis.task.execute` flows showed
//! `events: []`. This persister closes that gap.
//!
//! # Sequence numbering
//!
//! Each execution has its own monotonic counter starting at
//! `1_000_000_000_000` (10^12) — far above any plausible Temporal history
//! index. The Temporal listener and the persister therefore write into the
//! same `(execution_id, sequence_number)` UNIQUE space without colliding,
//! and `find_events_by_execution` returns them interleaved by sequence.
//!
//! The counter lives in this process. The first time this process persists
//! an event of an execution, it continues after the highest in-process
//! sequence number already stored for that execution, so an execution that
//! outlived the process that started it (the restart pass's
//! `ExecutionFailed` for an execution an earlier process left running) gets
//! its later events recorded instead of colliding with the earlier
//! process's and being dropped by `ON CONFLICT DO NOTHING`.
//!
//! The container steps of one run end on several nodes at once, where two
//! counters would hand out the same numbers, and one node's rows would be
//! dropped. What a step used is numbered by the moment it ended instead, in
//! microseconds, above the same start (zaru ITEM-2019).
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Bridge in-memory `EventBus` → durable `execution_events` table
//! - **No event is missed while this process lives:** the persister reads the
//!   bus's execution trail, a queue apart from the broadcast ring, so a burst
//!   or a slow database delays rows and drops none (zaru ITEM-1466).

use crate::domain::events::ExecutionEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{WorkflowExecutionRepository, LOCAL_SEQUENCE_START};
use crate::infrastructure::event_bus::{event_not_recorded, EventBus, TRAIL_WRITE_LIMIT};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{info, warn};

// ============================================================================
// Service
// ============================================================================

/// Application service that persists [`ExecutionEvent`]s to the
/// `execution_events` audit-trail table.
pub struct ExecutionEventPersister {
    repository: Arc<dyn WorkflowExecutionRepository>,
    event_bus: Arc<EventBus>,
    /// Per-execution monotonic sequence counter. Mutex is fine — the persister
    /// is single-threaded (one tokio task) so contention is minimal; the
    /// `Mutex` is used purely so the test helper can assert state.
    sequence_counters: Arc<Mutex<HashMap<ExecutionId, i64>>>,
    /// The last number given to what a container step used.
    last_by_time: AtomicI64,
}

impl ExecutionEventPersister {
    /// Create a new persister bound to the given repository and event bus.
    pub fn new(repository: Arc<dyn WorkflowExecutionRepository>, event_bus: Arc<EventBus>) -> Self {
        Self {
            repository,
            event_bus,
            sequence_counters: Arc::new(Mutex::new(HashMap::new())),
            last_by_time: AtomicI64::new(0),
        }
    }

    /// The number of a row told by its time: the same moment on this process
    /// gets the next one.
    fn sequence_by_time(&self, at: DateTime<Utc>) -> i64 {
        let by_time = LOCAL_SEQUENCE_START.saturating_add(at.timestamp_micros());
        let after = |last: i64| by_time.max(last.saturating_add(1));
        let last = self
            .last_by_time
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| Some(after(last)))
            .unwrap_or_else(|last| last);
        after(last)
    }

    /// Spawn the background persistence task.
    ///
    /// The task subscribes to the event bus and persists every
    /// [`ExecutionEvent`] it observes, one after the other. An event that
    /// could not be written is counted and logged as an error with its
    /// execution's id, and the persister goes on.
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        info!("ExecutionEvent persister started (audit trail enabled)");

        // Subscribe before the task is spawned, so an event published right
        // after `start` returns (the start-up restart pass publishes at once)
        // is received rather than published before the task subscribed.
        let mut receiver = self.event_bus.subscribe_execution_trail();
        tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                let written = tokio::time::timeout(TRAIL_WRITE_LIMIT, self.persist(&event)).await;
                let reason = match written {
                    Ok(Ok(())) => continue,
                    Ok(Err(e)) => e,
                    Err(_) => format!("not written within {TRAIL_WRITE_LIMIT:?}"),
                };
                let run = execution_id_for(&event).0;
                event_not_recorded("execution", run, event_type_str(&event), &reason);
            }
            info!("execution event persister: event bus closed; shutting down");
        })
    }

    async fn persist(&self, event: &ExecutionEvent) -> Result<(), String> {
        let execution_id = execution_id_for(event);
        let iteration_number = iteration_number_for(event);
        let event_type = event_type_str(event).to_string();

        let payload =
            serde_json::to_value(event).map_err(|e| format!("serialize ExecutionEvent: {e}"))?;

        let sequence_number = if let ExecutionEvent::ContainerStepUsed { ended_at, .. } = event {
            self.sequence_by_time(*ended_at)
        } else {
            let mut counters = self.sequence_counters.lock().await;
            let counter = match counters.entry(execution_id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(self.next_sequence_after_stored(execution_id).await)
                }
            };
            let n = *counter;
            *counter = counter.saturating_add(1);
            n
        };

        self.repository
            .append_event(
                execution_id,
                sequence_number,
                event_type,
                payload,
                iteration_number,
            )
            .await
            .map_err(|e| format!("repository.append_event: {e}"))
    }

    /// The first in-process sequence number this process may use for
    /// `execution_id`: one past the highest in-process number already stored
    /// for it (an earlier process's events), else [`LOCAL_SEQUENCE_START`].
    /// A failed read is logged and falls back to the start, which is what
    /// every event used before this lookup existed.
    async fn next_sequence_after_stored(&self, execution_id: ExecutionId) -> i64 {
        const PAGE: usize = 500;
        let mut offset = 0usize;
        let mut highest: Option<i64> = None;
        loop {
            match self
                .repository
                .find_events_by_execution(execution_id, PAGE, offset)
                .await
            {
                Ok(page) => {
                    let len = page.len();
                    highest = page
                        .iter()
                        .map(|record| record.sequence)
                        .filter(|sequence| *sequence >= LOCAL_SEQUENCE_START)
                        .chain(highest)
                        .max();
                    if len < PAGE {
                        break;
                    }
                    offset += len;
                }
                Err(e) => {
                    warn!(
                        execution_id = %execution_id,
                        error = %e,
                        "could not read the stored events of an execution; its in-process sequence starts at the beginning"
                    );
                    break;
                }
            }
        }
        highest.map_or(LOCAL_SEQUENCE_START, |h| h.saturating_add(1))
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn execution_id_for(event: &ExecutionEvent) -> ExecutionId {
    match event {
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
        | ExecutionEvent::ContainerStepUsed { execution_id, .. } => *execution_id,
        // Variants not enumerated above use serde to extract the field. This
        // is robust against new variants and is only used as a last resort —
        // the common path matches above with no allocation.
        other => match serde_json::to_value(other).ok().and_then(|v| {
            v.as_object()
                .and_then(|o| o.values().next().cloned())
                .and_then(|inner| {
                    inner
                        .get("execution_id")
                        .and_then(|id| id.as_str())
                        .and_then(|s| uuid::Uuid::parse_str(s).ok())
                })
        }) {
            Some(uuid) => ExecutionId(uuid),
            None => ExecutionId(uuid::Uuid::nil()),
        },
    }
}

fn iteration_number_for(event: &ExecutionEvent) -> Option<u8> {
    match event {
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
        _ => None,
    }
}

fn event_type_str(event: &ExecutionEvent) -> &'static str {
    match event {
        ExecutionEvent::ExecutionStarted { .. } => "ExecutionStarted",
        ExecutionEvent::IterationStarted { .. } => "IterationStarted",
        ExecutionEvent::IterationCompleted { .. } => "IterationCompleted",
        ExecutionEvent::IterationFailed { .. } => "IterationFailed",
        ExecutionEvent::RefinementApplied { .. } => "RefinementApplied",
        ExecutionEvent::ExecutionCompleted { .. } => "ExecutionCompleted",
        ExecutionEvent::ExecutionFailed { .. } => "ExecutionFailed",
        ExecutionEvent::ExecutionCancelled { .. } => "ExecutionCancelled",
        ExecutionEvent::ExecutionTimedOut { .. } => "ExecutionTimedOut",
        ExecutionEvent::ConsoleOutput { .. } => "ConsoleOutput",
        ExecutionEvent::LlmInteraction { .. } => "LlmInteraction",
        ExecutionEvent::LlmCallFailed { .. } => "LlmCallFailed",
        ExecutionEvent::ToolDispatched { .. } => "ToolDispatched",
        ExecutionEvent::ToolDispatchEnded { .. } => "ToolDispatchEnded",
        ExecutionEvent::InstanceSpawned { .. } => "InstanceSpawned",
        ExecutionEvent::InstanceTerminated { .. } => "InstanceTerminated",
        // AEGIS ADR-136 G13a: a run's repository rows, typed by name.
        ExecutionEvent::RepositoryPrepared { .. } => "repository_prepared",
        ExecutionEvent::RepositoryCommitted { .. } => "repository_committed",
        ExecutionEvent::RepositoryPushed { .. } => "repository_pushed",
        // AEGIS ADR-141's Update of 2026-10-15: a workflow run's landing, a
        // row of the run as its siblings are.
        ExecutionEvent::RepositoryLanded { .. } => "repository_landed",
        // What a container step used, on the run it belongs to.
        ExecutionEvent::ContainerStepUsed { .. } => "container_step_used",
        // A workflow state's output handler, on the run it belongs to.
        ExecutionEvent::OutputHandlerStarted { .. } => "OutputHandlerStarted",
        ExecutionEvent::OutputHandlerCompleted { .. } => "OutputHandlerCompleted",
        ExecutionEvent::OutputHandlerFailed { .. } => "OutputHandlerFailed",
        _ => "ExecutionEvent",
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::agent::AgentId;
    use crate::domain::execution::ExecutionId;
    use crate::domain::repository::RepositoryError;
    use crate::domain::tenant::TenantId;
    use crate::domain::workflow::{WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::RwLock;

    /// Recorded event tuple: (execution_id, sequence, event_type, payload,
    /// iteration). Aliased to keep the field type below the clippy
    /// `type_complexity` threshold.
    type RecordedEvent = (ExecutionId, i64, String, serde_json::Value, Option<u8>);

    /// Minimal recording repository — only `append_event` is exercised by the
    /// persister. All other methods return `Ok(...)` defaults.
    #[derive(Default)]
    struct RecordingRepo {
        events: RwLock<Vec<RecordedEvent>>,
        fail_after: AtomicUsize,
        hang_on: AtomicUsize,
        call_count: AtomicUsize,
    }

    impl RecordingRepo {
        fn new() -> Self {
            Self::default()
        }
        fn hang_on_call(&self, n: usize) {
            self.hang_on.store(n, Ordering::SeqCst);
        }
        fn fail_on_call(&self, n: usize) {
            self.fail_after.store(n, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl WorkflowExecutionRepository for RecordingRepo {
        async fn add_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }

        async fn remove_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }
        async fn save_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _execution: &WorkflowExecution,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_id_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _id: ExecutionId,
        ) -> Result<Option<WorkflowExecution>, RepositoryError> {
            Ok(None)
        }
        async fn find_active_for_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
        async fn find_by_workflow_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _workflow_id: WorkflowId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
        async fn list_paginated_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
        async fn list_paginated_all(
            &self,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            Ok(vec![])
        }
        async fn count_by_workflow_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _workflow_id: WorkflowId,
        ) -> Result<i64, RepositoryError> {
            Ok(0)
        }
        async fn update_temporal_linkage_for_tenant(
            &self,
            _tenant_id: &TenantId,
            _execution_id: ExecutionId,
            _temporal_workflow_id: &str,
            _temporal_run_id: &str,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }

        async fn append_event(
            &self,
            execution_id: ExecutionId,
            sequence_number: i64,
            event_type: String,
            payload: serde_json::Value,
            iteration_number: Option<u8>,
        ) -> Result<(), RepositoryError> {
            let n = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            let fail_at = self.fail_after.load(Ordering::SeqCst);
            if fail_at != 0 && n == fail_at {
                return Err(RepositoryError::Database("simulated failure".into()));
            }
            if n == self.hang_on.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.events.write().await.push((
                execution_id,
                sequence_number,
                event_type,
                payload,
                iteration_number,
            ));
            Ok(())
        }

        async fn find_events_by_execution(
            &self,
            id: ExecutionId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
            let mut stored: Vec<WorkflowExecutionEventRecord> = self
                .events
                .read()
                .await
                .iter()
                .filter(|(execution_id, ..)| *execution_id == id)
                .map(|(_, sequence, event_type, payload, iteration_number)| {
                    WorkflowExecutionEventRecord {
                        sequence: *sequence,
                        event_type: event_type.clone(),
                        state_name: None,
                        iteration_number: *iteration_number,
                        payload: payload.clone(),
                        recorded_at: chrono::Utc::now(),
                    }
                })
                .collect();
            stored.sort_by_key(|record| record.sequence);
            Ok(stored.into_iter().skip(offset).take(limit).collect())
        }

        async fn find_tenant_id_by_execution(
            &self,
            _id: ExecutionId,
        ) -> Result<Option<TenantId>, RepositoryError> {
            Ok(None)
        }
    }

    fn iteration_started(execution_id: ExecutionId, n: u8) -> ExecutionEvent {
        ExecutionEvent::IterationStarted {
            execution_id,
            agent_id: AgentId::new(),
            iteration_number: n,
            action: "test".to_string(),
            started_at: chrono::Utc::now(),
        }
    }

    fn execution_failed(execution_id: ExecutionId) -> ExecutionEvent {
        ExecutionEvent::ExecutionFailed {
            execution_id,
            agent_id: AgentId::new(),
            reason: crate::domain::execution::ORCHESTRATOR_RESTART_FAILURE_REASON.to_string(),
            total_iterations: 1,
            failed_at: chrono::Utc::now(),
        }
    }

    /// The daemon's restart pass publishes as soon as the persister has
    /// started; an event published right after `start` returns, before the
    /// persister's task has run, is persisted.
    #[tokio::test]
    async fn persister_records_an_event_published_right_after_start() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        let exec_id = ExecutionId::new();
        event_bus.publish_execution_event(execution_failed(exec_id));

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
        let events = repo.events.read().await.clone();
        assert_eq!(
            events.len(),
            1,
            "the event published right after start was not persisted: {events:?}"
        );
    }

    /// An execution an earlier process started already has in-process events
    /// stored from LOCAL_SEQUENCE_START on. The first event this process
    /// persists for it (the restart pass's ExecutionFailed) continues after
    /// them, so the store's ON CONFLICT DO NOTHING does not drop it.
    #[tokio::test]
    async fn persister_continues_after_the_sequence_an_earlier_process_stored() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let exec_id = ExecutionId::new();
        for (offset, event) in [iteration_started(exec_id, 0), iteration_started(exec_id, 1)]
            .into_iter()
            .enumerate()
        {
            repo.append_event(
                exec_id,
                LOCAL_SEQUENCE_START + offset as i64,
                event_type_str(&event).to_string(),
                serde_json::to_value(&event).unwrap(),
                iteration_number_for(&event),
            )
            .await
            .unwrap();
        }
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        event_bus.publish_execution_event(execution_failed(exec_id));
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let events = repo.events.read().await.clone();
        let failed: Vec<i64> = events
            .iter()
            .filter(|(_, _, event_type, ..)| event_type == "ExecutionFailed")
            .map(|(_, sequence, ..)| *sequence)
            .collect();
        assert_eq!(
            failed,
            vec![LOCAL_SEQUENCE_START + 2],
            "ExecutionFailed must take the next free sequence number"
        );
    }

    #[tokio::test]
    async fn persister_writes_events_to_repo() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        // Allow the spawned subscriber to register.
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let exec_id = ExecutionId::new();
        for n in 1..=3u8 {
            event_bus.publish_execution_event(iteration_started(exec_id, n));
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let events = repo.events.read().await.clone();
        assert_eq!(
            events.len(),
            3,
            "expected 3 persisted events, got {events:?}"
        );
        assert_eq!(events[0].1, LOCAL_SEQUENCE_START);
        assert_eq!(events[1].1, LOCAL_SEQUENCE_START + 1);
        assert_eq!(events[2].1, LOCAL_SEQUENCE_START + 2);
        for (_, _, event_type, _, _) in &events {
            assert_eq!(event_type, "IterationStarted");
        }
    }

    #[tokio::test]
    async fn persister_isolates_sequence_per_execution() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let a = ExecutionId::new();
        let b = ExecutionId::new();
        // Interleave: A1, B1, A2, B2, A3
        event_bus.publish_execution_event(iteration_started(a, 1));
        event_bus.publish_execution_event(iteration_started(b, 1));
        event_bus.publish_execution_event(iteration_started(a, 2));
        event_bus.publish_execution_event(iteration_started(b, 2));
        event_bus.publish_execution_event(iteration_started(a, 3));

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let events = repo.events.read().await.clone();
        let a_seqs: Vec<i64> = events
            .iter()
            .filter(|(id, ..)| *id == a)
            .map(|(_, s, ..)| *s)
            .collect();
        let b_seqs: Vec<i64> = events
            .iter()
            .filter(|(id, ..)| *id == b)
            .map(|(_, s, ..)| *s)
            .collect();
        assert_eq!(
            a_seqs,
            vec![
                LOCAL_SEQUENCE_START,
                LOCAL_SEQUENCE_START + 1,
                LOCAL_SEQUENCE_START + 2
            ]
        );
        assert_eq!(b_seqs, vec![LOCAL_SEQUENCE_START, LOCAL_SEQUENCE_START + 1]);
    }

    #[tokio::test]
    async fn persister_continues_on_repo_error() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        repo.fail_on_call(2); // second append_event returns Err
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let exec_id = ExecutionId::new();
        event_bus.publish_execution_event(iteration_started(exec_id, 1));
        event_bus.publish_execution_event(iteration_started(exec_id, 2));
        event_bus.publish_execution_event(iteration_started(exec_id, 3));

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        // Three append_event calls were made even though the second returned Err.
        assert_eq!(repo.call_count.load(Ordering::SeqCst), 3);
        // First and third stored; second was rejected.
        let events = repo.events.read().await.clone();
        assert_eq!(events.len(), 2);
    }

    /// A store that never answers one write does not keep the later events
    /// from being written.
    #[tokio::test(start_paused = true)]
    async fn a_write_that_never_ends_is_given_up() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        repo.hang_on_call(1);
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        let exec_id = ExecutionId::new();
        event_bus.publish_execution_event(iteration_started(exec_id, 1));
        event_bus.publish_execution_event(iteration_started(exec_id, 2));
        tokio::time::sleep(TRAIL_WRITE_LIMIT * 2).await;

        let stored: Vec<Option<u8>> = repo
            .events
            .read()
            .await
            .iter()
            .map(|(.., iteration)| *iteration)
            .collect();
        assert_eq!(stored, [Some(2)]);
    }

    /// zaru ITEM-1466: a burst larger than the bus's ring lost the events the
    /// persister had not yet read. The test's one thread publishes the whole
    /// burst before the persister runs again, so the persister is stalled for
    /// all of it; every event is stored, in order, all the same.
    #[tokio::test]
    async fn persister_stores_every_event_of_a_burst_larger_than_the_bus() {
        let event_bus = Arc::new(EventBus::new(100));
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        let exec_id = ExecutionId::new();
        for n in 1..=200u8 {
            event_bus.publish_execution_event(iteration_started(exec_id, n));
        }
        for _ in 0..100 {
            if repo.events.read().await.len() == 200 {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }

        let stored: Vec<Option<u8>> = repo
            .events
            .read()
            .await
            .iter()
            .map(|(.., iteration)| *iteration)
            .collect();
        assert_eq!(stored, (1..=200u8).map(Some).collect::<Vec<_>>());
    }

    /// Regression test for the FK-violation bug: events whose `ExecutionId` is
    /// rooted in the `executions` table (direct `aegis.task.execute`) — not
    /// `workflow_executions` — were rejected by the
    /// `execution_events_execution_id_fkey` FK and silently dropped, leaving
    /// `aegis.task.logs` returning empty events.
    ///
    /// The persister itself is correct; the FK is dropped in migration
    /// `028_execution_events_drop_fk.sql`. This test asserts the persister
    /// happily forwards a fresh, unknown UUID to `append_event` — exactly the
    /// path that the FK used to reject on the real DB.
    #[tokio::test]
    async fn persister_writes_event_for_executions_rooted_id() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();

        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // A fresh random UUID. Under the old schema the FK to
        // workflow_executions(id) would reject this on the real DB. Migration
        // 028 drops that FK; this test pins the persister contract on the
        // application side.
        let exec_id = ExecutionId::new();
        event_bus.publish_execution_event(iteration_started(exec_id, 1));

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let events = repo.events.read().await.clone();
        assert_eq!(
            events.len(),
            1,
            "expected 1 persisted event, got {events:?}"
        );
        assert_eq!(events[0].0, exec_id);
        assert_eq!(events[0].2, "IterationStarted");
    }

    /// The two dispatch events of AEGIS ADR-131 U34.
    fn tool_dispatched(execution_id: ExecutionId) -> ExecutionEvent {
        ExecutionEvent::ToolDispatched {
            execution_id,
            agent_id: AgentId::new(),
            iteration_number: 2,
            call_index: 0,
            tool_call_id: "call-1".to_string(),
            tool: "cmd.run".to_string(),
            arguments: serde_json::json!({"command": "pip install fpdf2"}),
            stdin_given: Some(false),
            status: "dispatched".to_string(),
            sentence: None,
            refused_by: None,
            dispatch_id: Some(crate::domain::shared_kernel::DispatchId::new()),
            dispatched_at: chrono::Utc::now(),
        }
    }

    fn tool_dispatch_ended(execution_id: ExecutionId) -> ExecutionEvent {
        ExecutionEvent::ToolDispatchEnded {
            execution_id,
            agent_id: AgentId::new(),
            iteration_number: 2,
            call_index: 0,
            dispatch_id: crate::domain::shared_kernel::DispatchId::new(),
            tool_call_id: "call-1".to_string(),
            tool: "cmd.run".to_string(),
            status: "failed".to_string(),
            exit_code: 1,
            sentence: Some("exited with code 1: no network".to_string()),
            duration_ms: 12,
            ended_at: chrono::Utc::now(),
        }
    }

    /// AEGIS ADR-131 U34: a tool dispatch and its end are stored under their
    /// own event types, with the try they belong to, so `aegis.task.logs`
    /// shows them as what they are.
    #[tokio::test]
    async fn tool_dispatch_events_are_stored_with_their_type_and_try() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();
        let exec_id = ExecutionId::new();
        event_bus.publish_execution_event(tool_dispatched(exec_id));
        event_bus.publish_execution_event(tool_dispatch_ended(exec_id));
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
        while repo.events.read().await.len() < 2 && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
            tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
        }
        let stored: Vec<(ExecutionId, String, Option<u8>)> = repo
            .events
            .read()
            .await
            .iter()
            .map(|(id, _, event_type, _, iteration)| (*id, event_type.clone(), *iteration))
            .collect();
        assert_eq!(
            stored,
            vec![
                (exec_id, "ToolDispatched".to_string(), Some(2)),
                (exec_id, "ToolDispatchEnded".to_string(), Some(2)),
            ],
            "the dispatch events were stored as {stored:?}"
        );
    }

    /// AEGIS ADR-141's Update of 2026-10-15 (2): a workflow run's repository
    /// rows are typed by name, the landing as its siblings are, so the run's
    /// logs route answers each with its own event type.
    #[tokio::test]
    async fn repository_rows_are_stored_with_their_names() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();
        let run = ExecutionId::new();
        event_bus.publish_execution_event(ExecutionEvent::RepositoryPrepared {
            execution_id: run,
            agent_id: AgentId::new(),
            label: "app".to_string(),
            branch: "aegis/1234abcd".to_string(),
            started_from: "0123456789abcdef0123456789abcdef01234567".to_string(),
            created: true,
            tree_reset: crate::domain::git_repo::TreeReset::Hard,
            removed: vec!["test/".to_string()],
            removed_count: None,
            tests: None,
            remote_used: None,
            prepared_at: chrono::Utc::now(),
        });
        event_bus.publish_execution_event(ExecutionEvent::RepositoryLanded {
            execution_id: run,
            label: "app".to_string(),
            branch: "aegis/1234abcd".to_string(),
            git_ref: "main".to_string(),
            commit_sha: "89abcdef0123456789abcdef0123456789abcdef".to_string(),
            branch_url: crate::domain::secrets::RedactedUrl::new(
                "https://github.com/example/app/tree/aegis/1234abcd",
            ),
            landed_at: chrono::Utc::now(),
        });
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
        while repo.events.read().await.len() < 2 && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
            tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
        }
        let stored: Vec<(ExecutionId, String)> = repo
            .events
            .read()
            .await
            .iter()
            .map(|(id, _, event_type, ..)| (*id, event_type.clone()))
            .collect();
        assert_eq!(
            stored,
            vec![
                (run, "repository_prepared".to_string()),
                (run, "repository_landed".to_string()),
            ],
            "the repository rows were stored as {stored:?}"
        );
    }

    /// The steps of one run end on several nodes, each with a persister of its
    /// own. Two rows of one number would be one row in the table (zaru
    /// ITEM-2019).
    #[tokio::test]
    async fn what_two_nodes_steps_used_is_stored_in_two_rows() {
        let repo = Arc::new(RecordingRepo::new());
        let run = ExecutionId::new();
        let ended_at = chrono::Utc::now();
        for (node, step) in ["build", "test"].into_iter().enumerate() {
            let event_bus = Arc::new(EventBus::with_default_capacity());
            let persister = Arc::new(ExecutionEventPersister::new(
                repo.clone(),
                event_bus.clone(),
            ));
            let _h = persister.start();
            for twice in 0..2 {
                event_bus.publish_execution_event(ExecutionEvent::ContainerStepUsed {
                    execution_id: run,
                    state_name: step.to_uppercase(),
                    step_name: step.to_string(),
                    asked_memory_bytes: Some(1 << 30),
                    asked_cpu_millicores: Some(1000),
                    used: crate::domain::runtime::StepUse::default(),
                    exit_code: Some(0),
                    duration_ms: 1000,
                    // Both of a node's rows at one moment, the nodes' apart.
                    ended_at: ended_at + chrono::Duration::milliseconds(node as i64),
                });
                let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
                while repo.events.read().await.len() < 2 * node + twice + 1
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
                }
            }
        }
        let events = repo.events.read().await.clone();
        assert_eq!(events.len(), 4, "{events:?}");
        assert!(events.iter().all(|(id, sequence, name, ..)| *id == run
            && *sequence >= LOCAL_SEQUENCE_START
            && name == "container_step_used"));
        let numbers: std::collections::HashSet<i64> =
            events.iter().map(|(_, sequence, ..)| *sequence).collect();
        assert_eq!(numbers.len(), 4, "{events:?}");
    }

    /// An output handler's start and outcome are stored under their own
    /// names, so a workflow run's logs say what its handler did, with
    /// `required: false` too.
    #[tokio::test]
    async fn output_handler_events_are_stored_with_their_names() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repo = Arc::new(RecordingRepo::new());
        let persister = Arc::new(ExecutionEventPersister::new(
            repo.clone(),
            event_bus.clone(),
        ));
        let _h = persister.start();
        let run = ExecutionId::new();
        event_bus.publish_execution_event(ExecutionEvent::OutputHandlerStarted {
            execution_id: run,
            handler_type: "agent".to_string(),
        });
        event_bus.publish_execution_event(ExecutionEvent::OutputHandlerFailed {
            execution_id: run,
            handler_type: "agent".to_string(),
            error: "Output handler agent 'echo' not found".to_string(),
        });
        event_bus.publish_execution_event(ExecutionEvent::OutputHandlerCompleted {
            execution_id: run,
            handler_type: "agent".to_string(),
            result: None,
        });
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(10);
        while repo.events.read().await.len() < 3 && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
            tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
        }
        let stored: Vec<(ExecutionId, String)> = repo
            .events
            .read()
            .await
            .iter()
            .map(|(id, _, event_type, ..)| (*id, event_type.clone()))
            .collect();
        assert_eq!(
            stored,
            vec![
                (run, "OutputHandlerStarted".to_string()),
                (run, "OutputHandlerFailed".to_string()),
                (run, "OutputHandlerCompleted".to_string()),
            ],
            "the output handler events were stored as {stored:?}"
        );
    }
}

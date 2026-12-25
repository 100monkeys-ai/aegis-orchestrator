// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Storage Event Persister Application Service
//!
//! Subscribes to storage events from the event bus and persists them to
//! the StorageEventRepository for audit trail and forensic analysis.
//!
//! Implements the application layer pattern per AGENTS.md Section 9:
//! - Coordinates domain (StorageEvent) and infrastructure (EventBus, Repository)
//! - No business logic (just orchestration)
//! - Handles errors without crashing the orchestrator
//!
//! Related ADRs:
//! - ADR-036: NFS Server Gateway Architecture (audit trail requirement)
//! - ADR-030: Event Bus Architecture (pub/sub mechanism)
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for storage event persister

use crate::application::nfs_gateway::NfsVolumeRegistry;
use crate::domain::repository::StorageEventRepository;
use crate::infrastructure::event_bus::{DomainEvent, EventBus};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

// ============================================================================
// Service
// ============================================================================

/// Application service that persists storage events to database
///
/// Runs as a background task consuming events from the event bus.
/// Never crashes the orchestrator - all errors are logged and ignored.
pub struct StorageEventPersister {
    repository: Arc<dyn StorageEventRepository>,
    event_bus: Arc<EventBus>,
    /// The registry that knows which execution ids are git steps' and which
    /// are harness children's.
    volume_registry: Option<NfsVolumeRegistry>,
}

impl StorageEventPersister {
    /// Create new persister with repository and event bus
    pub fn new(repository: Arc<dyn StorageEventRepository>, event_bus: Arc<EventBus>) -> Self {
        Self {
            repository,
            event_bus,
            volume_registry: None,
        }
    }

    /// Persist the events of the git steps `registry` marks as the steps'
    /// own (`StorageEventRepository::save_for_git_step`).
    pub fn with_volume_registry(mut self, registry: NfsVolumeRegistry) -> Self {
        self.volume_registry = Some(registry);
        self
    }

    /// Persist one event under its owner.
    async fn persist(
        &self,
        event: &crate::domain::events::StorageEvent,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        let (of_git_step, of_harness) = match (&self.volume_registry, event.execution_id()) {
            (Some(registry), Some(id)) => (registry.is_git_step(id), registry.is_harness(id)),
            _ => (false, false),
        };
        if of_git_step {
            self.repository.save_for_git_step(event).await
        } else if of_harness {
            self.repository.save_for_harness(event).await
        } else {
            self.repository.save(event).await
        }
    }

    /// Start the background persistence task
    ///
    /// Spawns a tokio task that subscribes to the event bus and persists
    /// storage events. Returns a handle that can be used to await shutdown.
    ///
    /// The task runs indefinitely until the event bus is closed (orchestrator shutdown).
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        info!("Starting storage event persister background task");

        tokio::spawn(async move {
            let mut receiver = self.event_bus.subscribe();
            let mut events_processed = 0u64;
            let mut errors_encountered = 0u64;

            loop {
                match receiver.recv().await {
                    Ok(DomainEvent::Storage(storage_event)) => {
                        events_processed += 1;

                        // Log every 100 events for observability
                        if events_processed.is_multiple_of(100) {
                            debug!(
                                "Storage event persister processed {} events ({} errors)",
                                events_processed, errors_encountered
                            );
                        }

                        // Persist to database
                        if let Err(e) = self.persist(&storage_event).await {
                            errors_encountered += 1;
                            error!(
                                event = ?storage_event,
                                error = ?e,
                                "Failed to persist storage event to database"
                            );

                            // Log warning every 10 errors to avoid spam
                            if errors_encountered.is_multiple_of(10) {
                                warn!(
                                    "Storage event persistence has failed {} times",
                                    errors_encountered
                                );
                            }
                        }
                    }
                    Ok(_other_event) => {
                        // Ignore non-storage events
                        continue;
                    }
                    Err(e) => {
                        match e {
                            crate::infrastructure::event_bus::EventBusError::Closed => {
                                info!(
                                    "Event bus closed, shutting down storage event persister \
                                     (processed {} events, {} errors)",
                                    events_processed, errors_encountered
                                );
                                break;
                            }
                            crate::infrastructure::event_bus::EventBusError::Lagged(n) => {
                                warn!(
                                    "Storage event persister lagged by {} events, \
                                     some audit trail data may be lost",
                                    n
                                );
                                // Continue processing, don't crash
                            }
                            _ => {
                                error!(
                                    error = ?e,
                                    "Unexpected error receiving event from bus"
                                );
                                // Continue processing, don't crash
                            }
                        }
                    }
                }
            }

            info!(
                "Storage event persister shut down gracefully \
                 (processed {} events, {} errors)",
                events_processed, errors_encountered
            );
        })
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::infrastructure::repositories::InMemoryStorageEventRepository;
    use chrono::Utc;

    #[tokio::test]
    async fn test_persister_processes_storage_events() {
        // Arrange
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repository = Arc::new(InMemoryStorageEventRepository::new());
        let persister = Arc::new(StorageEventPersister::new(
            repository.clone(),
            event_bus.clone(),
        ));

        // Start background task
        use crate::domain::events::StorageEvent;
        use crate::domain::execution::ExecutionId;
        use crate::domain::volume::VolumeId;
        use chrono::Utc;

        let _handle = persister.start();

        // Give time for subscription
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Act: Publish storage event
        let event = StorageEvent::FileOpened {
            execution_id: Some(ExecutionId::new()),
            workflow_execution_id: None,
            volume_id: VolumeId::new(),
            path: "/workspace/test.txt".to_string(),
            open_mode: "read".to_string(),
            opened_at: Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        };

        event_bus.publish_storage_event(event.clone());

        // Give time for async persistence
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Assert: Event was persisted
        assert!(
            matches!(event, StorageEvent::FileOpened { .. }),
            "Test setup error: expected FileOpened event, got {event:?}"
        );
        let StorageEvent::FileOpened { volume_id, .. } = &event else {
            return;
        };
        let volume_id = *volume_id;
        let persisted_events = repository
            .find_by_volume(
                volume_id, None, // No limit
            )
            .await
            .unwrap();

        assert_eq!(persisted_events.len(), 1);
    }

    #[tokio::test]
    async fn test_persister_ignores_non_storage_events() {
        // Arrange
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let repository = Arc::new(InMemoryStorageEventRepository::new());
        let persister = Arc::new(StorageEventPersister::new(
            repository.clone(),
            event_bus.clone(),
        ));

        let _handle = persister.start();
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Act: Publish non-storage event
        let execution_event = crate::domain::events::ExecutionEvent::ExecutionStarted {
            execution_id: ExecutionId::new(),
            agent_id: crate::domain::agent::AgentId::new(),
            started_at: Utc::now(),
            connections_dropped: Vec::new(),
        };

        event_bus.publish_execution_event(execution_event);
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Assert: No events persisted (repository should be empty)
        // We can't directly check if repository is empty without exposing list_all,
        // so this is implicit - the test passes if no panics occur
    }

    /// Records which save each event went to.
    #[derive(Default)]
    struct Owners {
        executions: parking_lot::Mutex<Vec<Option<ExecutionId>>>,
        git_steps: parking_lot::Mutex<Vec<Option<ExecutionId>>>,
    }

    #[async_trait::async_trait]
    impl StorageEventRepository for Owners {
        async fn save(
            &self,
            event: &crate::domain::events::StorageEvent,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.executions.lock().push(event.execution_id());
            Ok(())
        }
        async fn save_for_git_step(
            &self,
            event: &crate::domain::events::StorageEvent,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.git_steps.lock().push(event.execution_id());
            Ok(())
        }
        async fn find_by_execution(
            &self,
            _: ExecutionId,
            _: Option<usize>,
        ) -> Result<
            Vec<crate::domain::events::StorageEvent>,
            crate::domain::repository::RepositoryError,
        > {
            Ok(vec![])
        }
        async fn find_by_volume(
            &self,
            _: crate::domain::volume::VolumeId,
            _: Option<usize>,
        ) -> Result<
            Vec<crate::domain::events::StorageEvent>,
            crate::domain::repository::RepositoryError,
        > {
            Ok(vec![])
        }
        async fn find_violations(
            &self,
            _: Option<ExecutionId>,
        ) -> Result<
            Vec<crate::domain::events::StorageEvent>,
            crate::domain::repository::RepositoryError,
        > {
            Ok(vec![])
        }
    }

    fn written(execution_id: ExecutionId) -> crate::domain::events::StorageEvent {
        crate::domain::events::StorageEvent::FileWritten {
            execution_id: Some(execution_id),
            workflow_execution_id: None,
            user_id: None,
            volume_id: crate::domain::volume::VolumeId::new(),
            path: "/.git/config".to_string(),
            offset: 0,
            bytes_written: 10,
            duration_ms: 1,
            written_at: Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        }
    }

    /// `storage-faults` (b): a git step's events were saved as an
    /// execution's, whose id names no execution, and every one was refused.
    /// An event raised under a git step is saved as the step's; an
    /// execution's stays the execution's.
    #[tokio::test]
    async fn a_git_steps_events_are_saved_as_the_steps() {
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let owners = Arc::new(Owners::default());
        let registry = NfsVolumeRegistry::new();
        let step = ExecutionId::new();
        registry.mark_git_step(step);
        let execution = ExecutionId::new();
        let persister = Arc::new(
            StorageEventPersister::new(owners.clone(), event_bus.clone())
                .with_volume_registry(registry),
        );
        let _handle = persister.start();
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        event_bus.publish_storage_event(written(step));
        event_bus.publish_storage_event(written(execution));
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        assert_eq!(*owners.git_steps.lock(), vec![Some(step)]);
        assert_eq!(*owners.executions.lock(), vec![Some(execution)]);
    }
}

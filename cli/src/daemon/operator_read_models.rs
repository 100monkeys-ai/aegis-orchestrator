// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::RwLock;

use aegis_orchestrator_core::domain::events::{
    PolicyEvent, SealEvent, StimulusEvent, StorageEvent,
};
use aegis_orchestrator_core::domain::repository::{RepositoryError, StorageEventRepository};
use aegis_orchestrator_core::domain::stimulus::StimulusId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError};

const DEFAULT_CAPACITY: usize = 512;

#[derive(Debug, Clone, Serialize)]
pub struct StimulusView {
    pub stimulus_id: String,
    pub source: String,
    pub status: String,
    pub workflow_id: Option<String>,
    pub confidence: Option<f64>,
    pub routing_mode: Option<String>,
    pub rejection_reason: Option<String>,
    pub classification_error: Option<String>,
    pub received_at: DateTime<Utc>,
    pub last_event_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecurityIncidentView {
    pub category: String,
    pub severity: String,
    pub agent_id: Option<String>,
    pub execution_id: Option<String>,
    pub session_id: Option<String>,
    pub tool_name: Option<String>,
    pub details: String,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageViolationView {
    pub category: String,
    pub execution_id: String,
    pub volume_id: Option<String>,
    pub path: Option<String>,
    pub operation: Option<String>,
    pub details: String,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Default)]
struct OperatorReadModelState {
    stimuli: HashMap<StimulusId, StimulusView>,
    security_incidents: VecDeque<SecurityIncidentView>,
}

#[derive(Clone)]
pub struct OperatorReadModelStore {
    state: Arc<RwLock<OperatorReadModelState>>,
    capacity: usize,
}

impl OperatorReadModelStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(RwLock::new(OperatorReadModelState::default())),
            capacity: DEFAULT_CAPACITY,
        })
    }

    pub fn spawn_collector(event_bus: Arc<EventBus>) -> Arc<Self> {
        let store = Self::new();
        let collector = store.clone();
        let mut receiver = event_bus.subscribe();
        tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => collector.record_event(event).await,
                    // The bus logs and counts what was missed; the views go on
                    // from the oldest event it still holds.
                    Err(EventBusError::Lagged(_) | EventBusError::Empty) => continue,
                    Err(EventBusError::Closed) => break,
                }
            }
        });
        store
    }

    pub async fn record_event(&self, event: DomainEvent) {
        let mut state = self.state.write().await;
        match event {
            DomainEvent::Stimulus(stimulus_event) => {
                apply_stimulus_event(&mut state.stimuli, &stimulus_event);
            }
            DomainEvent::Seal(seal_event) => {
                if let Some(incident) = security_incident_from_seal(&seal_event) {
                    push_bounded(&mut state.security_incidents, incident, self.capacity);
                }
            }
            DomainEvent::Policy(policy_event) => {
                if let Some(incident) = security_incident_from_policy(&policy_event) {
                    push_bounded(&mut state.security_incidents, incident, self.capacity);
                }
            }
            _ => {}
        }
    }

    pub async fn list_stimuli(&self) -> Vec<StimulusView> {
        let state = self.state.read().await;
        let mut items: Vec<StimulusView> = state.stimuli.values().cloned().collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.last_event_at));
        items
    }

    pub async fn get_stimulus(&self, stimulus_id: StimulusId) -> Option<StimulusView> {
        let state = self.state.read().await;
        state.stimuli.get(&stimulus_id).cloned()
    }

    pub async fn list_security_incidents(&self) -> Vec<SecurityIncidentView> {
        let state = self.state.read().await;
        state.security_incidents.iter().cloned().collect()
    }
}

/// How many refused storage operations of any one run or person the
/// operators' page shows, so that each of them has a place on it.
pub const STORAGE_VIOLATIONS_PER_OWNER: usize = 5;

/// The operators' page of refused storage operations: the newest of every run
/// and person, newest first, `limit` at most.
pub async fn storage_violation_views(
    repository: &dyn StorageEventRepository,
    limit: usize,
) -> Result<Vec<StorageViolationView>, RepositoryError> {
    let events = repository
        .find_recent_violations(STORAGE_VIOLATIONS_PER_OWNER, limit)
        .await?;
    Ok(events.iter().map(storage_violation_event_view).collect())
}

/// Build a `StorageViolationView` from a `StorageEvent` that represents a storage *violation*.
///
/// Only the four true-violation variants of `StorageEvent` are handled:
/// `PathTraversalBlocked`, `FilesystemPolicyViolation`, `QuotaExceeded`, and
/// `UnauthorizedVolumeAccess`. Benign audit variants (`FileOpened`, `FileRead`,
/// `FileWritten`, etc.) must never be passed; doing so will panic at runtime.
/// Callers must ensure only these violation variants are passed (for example,
/// by using `StorageEventRepository::find_recent_violations`, which already
/// filters to these four variants).
pub fn storage_violation_event_view(event: &StorageEvent) -> StorageViolationView {
    match event {
        StorageEvent::PathTraversalBlocked {
            execution_id,
            attempted_path,
            blocked_at,
            workflow_execution_id: _,
            transport: _,
        } => StorageViolationView {
            category: "path_traversal_blocked".to_string(),
            execution_id: execution_id
                .as_ref()
                .map(|id| id.0.to_string())
                .unwrap_or_default(),
            volume_id: None,
            path: Some(attempted_path.clone()),
            operation: Some("path_traversal".to_string()),
            details: "Path traversal was blocked before reaching storage".to_string(),
            occurred_at: *blocked_at,
        },
        StorageEvent::FilesystemPolicyViolation {
            execution_id,
            volume_id,
            operation,
            path,
            policy_rule,
            violated_at,
            ..
        } => StorageViolationView {
            category: "filesystem_policy_violation".to_string(),
            execution_id: execution_id
                .as_ref()
                .map(|id| id.0.to_string())
                .unwrap_or_default(),
            volume_id: Some(volume_id.0.to_string()),
            path: Some(path.clone()),
            operation: Some(operation.clone()),
            details: format!("Policy rule violated: {policy_rule}"),
            occurred_at: *violated_at,
        },
        StorageEvent::QuotaExceeded {
            execution_id,
            volume_id,
            requested_bytes,
            available_bytes,
            exceeded_at,
            ..
        } => StorageViolationView {
            category: "quota_exceeded".to_string(),
            execution_id: execution_id
                .as_ref()
                .map(|id| id.0.to_string())
                .unwrap_or_default(),
            volume_id: Some(volume_id.0.to_string()),
            path: None,
            operation: Some("quota".to_string()),
            details: format!(
                "Requested {requested_bytes} bytes but only {available_bytes} bytes were available"
            ),
            occurred_at: *exceeded_at,
        },
        StorageEvent::UnauthorizedVolumeAccess {
            execution_id,
            volume_id,
            attempted_at,
            ..
        } => StorageViolationView {
            category: "unauthorized_volume_access".to_string(),
            execution_id: execution_id
                .as_ref()
                .map(|id| id.0.to_string())
                .unwrap_or_default(),
            volume_id: Some(volume_id.0.to_string()),
            path: None,
            operation: Some("access".to_string()),
            details: "Unauthorized volume access was blocked".to_string(),
            occurred_at: *attempted_at,
        },
        other => unreachable!(
            "storage_violation_event_view called with a non-violation StorageEvent: {other:?}"
        ),
    }
}

fn stimulus_event_id(event: &StimulusEvent) -> StimulusId {
    match event {
        StimulusEvent::StimulusReceived { stimulus_id, .. }
        | StimulusEvent::StimulusClassified { stimulus_id, .. }
        | StimulusEvent::StimulusRejected { stimulus_id, .. }
        | StimulusEvent::ClassificationFailed { stimulus_id, .. } => *stimulus_id,
    }
}

fn apply_stimulus_event(stimuli: &mut HashMap<StimulusId, StimulusView>, event: &StimulusEvent) {
    let id = stimulus_event_id(event);
    match event {
        StimulusEvent::StimulusReceived {
            stimulus_id,
            source,
            received_at,
        } => {
            stimuli.insert(
                *stimulus_id,
                StimulusView {
                    stimulus_id: stimulus_id.to_string(),
                    source: source.clone(),
                    status: "received".to_string(),
                    workflow_id: None,
                    confidence: None,
                    routing_mode: None,
                    rejection_reason: None,
                    classification_error: None,
                    received_at: *received_at,
                    last_event_at: *received_at,
                },
            );
        }
        StimulusEvent::StimulusClassified {
            workflow_id,
            confidence,
            routing_mode,
            classified_at,
            ..
        } => {
            let entry = stimuli.entry(id).or_insert_with(|| StimulusView {
                stimulus_id: id.to_string(),
                source: "unknown".to_string(),
                status: "classified".to_string(),
                workflow_id: None,
                confidence: None,
                routing_mode: None,
                rejection_reason: None,
                classification_error: None,
                received_at: *classified_at,
                last_event_at: *classified_at,
            });
            entry.status = "classified".to_string();
            entry.workflow_id = Some(workflow_id.clone());
            entry.confidence = Some(*confidence);
            entry.routing_mode = Some(routing_mode.clone());
            entry.last_event_at = *classified_at;
        }
        StimulusEvent::StimulusRejected {
            reason,
            rejected_at,
            ..
        } => {
            let entry = stimuli.entry(id).or_insert_with(|| StimulusView {
                stimulus_id: id.to_string(),
                source: "unknown".to_string(),
                status: "rejected".to_string(),
                workflow_id: None,
                confidence: None,
                routing_mode: None,
                rejection_reason: None,
                classification_error: None,
                received_at: *rejected_at,
                last_event_at: *rejected_at,
            });
            entry.status = "rejected".to_string();
            entry.rejection_reason = Some(reason.clone());
            entry.last_event_at = *rejected_at;
        }
        StimulusEvent::ClassificationFailed {
            error, failed_at, ..
        } => {
            let entry = stimuli.entry(id).or_insert_with(|| StimulusView {
                stimulus_id: id.to_string(),
                source: "unknown".to_string(),
                status: "classification_failed".to_string(),
                workflow_id: None,
                confidence: None,
                routing_mode: None,
                rejection_reason: None,
                classification_error: None,
                received_at: *failed_at,
                last_event_at: *failed_at,
            });
            entry.status = "classification_failed".to_string();
            entry.classification_error = Some(error.clone());
            entry.last_event_at = *failed_at;
        }
    }
}

fn security_incident_from_seal(event: &SealEvent) -> Option<SecurityIncidentView> {
    match event {
        SealEvent::PolicyViolationBlocked {
            agent_id,
            execution_id,
            tool_name,
            violation_type,
            details,
            blocked_at,
        } => Some(SecurityIncidentView {
            category: "seal_policy_violation_blocked".to_string(),
            severity: "high".to_string(),
            agent_id: Some(agent_id.0.to_string()),
            execution_id: Some(execution_id.0.to_string()),
            session_id: None,
            tool_name: Some(tool_name.clone()),
            details: format!("{violation_type:?}: {details}"),
            occurred_at: *blocked_at,
        }),
        SealEvent::SessionRevoked {
            session_id,
            agent_id,
            reason,
            revoked_at,
        } => Some(SecurityIncidentView {
            category: "seal_session_revoked".to_string(),
            severity: "medium".to_string(),
            agent_id: Some(agent_id.0.to_string()),
            execution_id: None,
            session_id: Some(session_id.clone()),
            tool_name: None,
            details: reason.clone(),
            occurred_at: *revoked_at,
        }),
        _ => None,
    }
}

fn security_incident_from_policy(event: &PolicyEvent) -> Option<SecurityIncidentView> {
    match event {
        PolicyEvent::PolicyViolationAttempted {
            agent_id,
            violation_type,
            details,
            attempted_at,
        } => Some(SecurityIncidentView {
            category: "policy_violation_attempted".to_string(),
            severity: "medium".to_string(),
            agent_id: Some(agent_id.0.to_string()),
            execution_id: None,
            session_id: None,
            tool_name: Some(violation_type.clone()),
            details: details.clone(),
            occurred_at: *attempted_at,
        }),
        PolicyEvent::PolicyViolationBlocked {
            agent_id,
            violation_type,
            details,
            blocked_at,
        } => Some(SecurityIncidentView {
            category: "policy_violation_blocked".to_string(),
            severity: "high".to_string(),
            agent_id: Some(agent_id.0.to_string()),
            execution_id: None,
            session_id: None,
            tool_name: Some(violation_type.clone()),
            details: details.clone(),
            occurred_at: *blocked_at,
        }),
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, capacity: usize) {
    queue.push_front(item);
    while queue.len() > capacity {
        queue.pop_back();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::volume::VolumeId;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryStorageEventRepository;

    fn refused(run: ExecutionId) -> StorageEvent {
        StorageEvent::QuotaExceeded {
            execution_id: Some(run),
            workflow_execution_id: None,
            user_id: None,
            volume_id: VolumeId::new(),
            requested_bytes: 1001,
            available_bytes: 1000,
            exceeded_at: Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        }
    }

    /// The operators' page shows a few refused operations of each run: one
    /// run's 200 leave another run's one on the page.
    #[tokio::test]
    async fn the_page_of_refused_operations_shows_every_run() {
        let repository = InMemoryStorageEventRepository::new();
        let quiet = ExecutionId::new();
        let busy = ExecutionId::new();
        repository.save(&refused(quiet)).await.unwrap();
        for _ in 0..200 {
            repository.save(&refused(busy)).await.unwrap();
        }

        let views = storage_violation_views(&repository, 100).await.unwrap();
        let of = |run: ExecutionId| {
            let run = run.0.to_string();
            views.iter().filter(|view| view.execution_id == run).count()
        };
        assert_eq!(of(busy), STORAGE_VIOLATIONS_PER_OWNER);
        assert_eq!(of(quiet), 1);
        assert_eq!(views.len(), STORAGE_VIOLATIONS_PER_OWNER + 1);
    }

    fn session_revoked(session_id: &str) -> SealEvent {
        SealEvent::SessionRevoked {
            session_id: session_id.to_string(),
            agent_id: AgentId::new(),
            reason: "test".to_string(),
            revoked_at: Utc::now(),
        }
    }

    async fn shows(store: &OperatorReadModelStore, session_id: &str) -> bool {
        for _ in 0..100 {
            if store
                .list_security_incidents()
                .await
                .iter()
                .any(|incident| incident.session_id.as_deref() == Some(session_id))
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    /// zaru ITEM-1466: the collector ended at its first `Lagged`, and the
    /// operator views stopped updating until a restart. The test's one
    /// thread publishes a burst larger than the bus before the collector
    /// runs again.
    #[tokio::test]
    async fn the_collector_survives_a_lag_and_keeps_updating() {
        let event_bus = Arc::new(EventBus::new(2));
        let store = OperatorReadModelStore::spawn_collector(event_bus.clone());
        event_bus.publish_seal_event(session_revoked("first"));
        assert!(
            shows(&store, "first").await,
            "an event published right after the spawn is collected"
        );

        for _ in 0..10 {
            event_bus.publish_seal_event(session_revoked("burst"));
        }
        assert!(shows(&store, "burst").await, "the end of the burst");

        event_bus.publish_seal_event(session_revoked("after"));
        assert!(shows(&store, "after").await, "an event after the lag");
    }
}

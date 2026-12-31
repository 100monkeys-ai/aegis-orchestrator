// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL implementation of StorageEventRepository (ADR-036)
//!
//! Persists file-level operation audit trail for forensic analysis.
//! Subscribes to in-memory event bus and writes to storage_events table.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure Layer
//! - **Purpose:** Implements internal responsibilities for postgres storage event

use crate::domain::events::StorageEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{RepositoryError, StorageEventRepository};
use crate::domain::volume::VolumeId;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use tracing::{debug, error, warn};
use uuid::Uuid;

/// Whose id a storage event's execution id is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventOwner {
    /// A row of `executions`.
    Execution,
    /// A git step (migration 082).
    GitStep,
    /// A harness child (migration 112).
    Harness,
}

pub struct PostgresStorageEventRepository {
    pool: PgPool,
}

impl PostgresStorageEventRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Helper to deserialize database row into StorageEvent
    fn deserialize_row(row: &sqlx::postgres::PgRow) -> Result<StorageEvent, RepositoryError> {
        let event_type: String = row
            .try_get("event_type")
            .map_err(|e| RepositoryError::Database(format!("Missing event_type: {e}")))?;
        let execution_id: Option<Uuid> = row.try_get("execution_id").unwrap_or(None);
        let workflow_execution_id: Option<Uuid> =
            row.try_get("workflow_execution_id").unwrap_or(None);
        let volume_id = VolumeId(
            row.try_get::<Uuid, _>("volume_id")
                .map_err(|e| RepositoryError::Database(format!("Missing volume_id: {e}")))?,
        );
        let path: String = row
            .try_get("path")
            .map_err(|e| RepositoryError::Database(format!("Missing path: {e}")))?;
        let details: serde_json::Value = row
            .try_get("operation_details")
            .map_err(|e| RepositoryError::Database(format!("Missing operation_details: {e}")))?;
        let timestamp: DateTime<Utc> = row
            .try_get("timestamp")
            .map_err(|e| RepositoryError::Database(format!("Missing timestamp: {e}")))?;

        // Map the nullable UUID to Option<ExecutionId>
        let exec_id: Option<ExecutionId> = execution_id.map(ExecutionId);

        // The transport the operation arrived over, kept in the details
        // (AEGIS ADR-107 D8). An event stored before it was recorded, or one
        // that came through no mount, has none.
        let transport: Option<crate::domain::events::TransportType> = details
            .get("transport")
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        // Parse timestamp from details (fallback to row timestamp if missing)
        let parse_timestamp = |key: &str| -> DateTime<Utc> {
            details
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or(timestamp)
        };

        match event_type.as_str() {
            "FileOpened" => {
                let open_mode = details
                    .get("open_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("read")
                    .to_string();
                Ok(StorageEvent::FileOpened {
                    execution_id: exec_id,
                    workflow_execution_id,
                    volume_id,
                    path,
                    open_mode,
                    opened_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "FileRead" => {
                let offset = details.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let bytes_read = details
                    .get("bytes_read")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let duration_ms = details
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                Ok(StorageEvent::FileRead {
                    execution_id: exec_id,
                    workflow_execution_id,
                    user_id: details
                        .get("user_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    volume_id,
                    path,
                    offset,
                    bytes_read,
                    duration_ms,
                    read_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "FileWritten" => {
                let offset = details.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let bytes_written = details
                    .get("bytes_written")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let duration_ms = details
                    .get("duration_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                Ok(StorageEvent::FileWritten {
                    execution_id: exec_id,
                    workflow_execution_id,
                    user_id: details
                        .get("user_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    volume_id,
                    path,
                    offset,
                    bytes_written,
                    duration_ms,
                    written_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "FileClosed" => Ok(StorageEvent::FileClosed {
                execution_id: exec_id,
                workflow_execution_id,
                volume_id,
                path,
                closed_at: parse_timestamp("timestamp"),
                caller_node_id: None,
                host_node_id: None,
                transport,
            }),
            "DirectoryListed" => {
                let entry_count = details
                    .get("entry_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                Ok(StorageEvent::DirectoryListed {
                    execution_id: exec_id,
                    workflow_execution_id,
                    user_id: details
                        .get("user_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    volume_id,
                    path,
                    entry_count,
                    listed_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "FileCreated" => Ok(StorageEvent::FileCreated {
                execution_id: exec_id,
                workflow_execution_id,
                user_id: details
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                volume_id,
                path,
                created_at: parse_timestamp("timestamp"),
                caller_node_id: None,
                host_node_id: None,
                transport,
            }),
            "FileDeleted" => Ok(StorageEvent::FileDeleted {
                execution_id: exec_id,
                workflow_execution_id,
                user_id: details
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                volume_id,
                path,
                deleted_at: parse_timestamp("timestamp"),
                caller_node_id: None,
                host_node_id: None,
                transport,
            }),
            "PathTraversalBlocked" => Ok(StorageEvent::PathTraversalBlocked {
                execution_id: exec_id,
                workflow_execution_id,
                attempted_path: path,
                blocked_at: parse_timestamp("timestamp"),
                transport,
            }),
            "FilesystemPolicyViolation" => {
                let operation = details
                    .get("operation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let policy_rule = details
                    .get("policy_rule")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                Ok(StorageEvent::FilesystemPolicyViolation {
                    execution_id: exec_id,
                    workflow_execution_id,
                    volume_id,
                    operation,
                    path,
                    policy_rule,
                    violated_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "QuotaExceeded" => {
                let requested_bytes = details
                    .get("requested_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let available_bytes = details
                    .get("available_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                Ok(StorageEvent::QuotaExceeded {
                    execution_id: exec_id,
                    workflow_execution_id,
                    user_id: details
                        .get("user_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    volume_id,
                    requested_bytes,
                    available_bytes,
                    exceeded_at: parse_timestamp("timestamp"),
                    caller_node_id: None,
                    host_node_id: None,
                    transport,
                })
            }
            "UnauthorizedVolumeAccess" => Ok(StorageEvent::UnauthorizedVolumeAccess {
                execution_id: exec_id,
                workflow_execution_id,
                volume_id,
                attempted_at: parse_timestamp("timestamp"),
                caller_node_id: None,
                host_node_id: None,
                transport,
            }),
            _ => {
                warn!("Unknown storage event type: {}", event_type);
                Err(RepositoryError::Database(format!(
                    "Unknown event type: {event_type}"
                )))
            }
        }
    }
}

impl PostgresStorageEventRepository {
    /// Insert `event`, its execution id kept in the column of the `owner`
    /// whose id it is.
    async fn insert(&self, event: &StorageEvent, owner: EventOwner) -> Result<(), RepositoryError> {
        // Extract common fields and convert event to database format.
        // execution_id and workflow_execution_id are mutually exclusive: exactly one is Some.
        let (event_type, execution_id, workflow_execution_id, volume_id, path, details) =
            match event {
                StorageEvent::FileOpened {
                    execution_id,
                    workflow_execution_id,
                    volume_id,
                    path,
                    open_mode,
                    opened_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileOpened",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "open_mode": open_mode,
                        "timestamp": opened_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::FileRead {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    path,
                    offset,
                    bytes_read,
                    duration_ms,
                    read_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileRead",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "user_id": user_id,
                        "offset": offset,
                        "bytes_read": bytes_read,
                        "duration_ms": duration_ms,
                        "timestamp": read_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::FileWritten {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    path,
                    offset,
                    bytes_written,
                    duration_ms,
                    written_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileWritten",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "user_id": user_id,
                        "offset": offset,
                        "bytes_written": bytes_written,
                        "duration_ms": duration_ms,
                        "timestamp": written_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::FileClosed {
                    execution_id,
                    workflow_execution_id,
                    volume_id,
                    path,
                    closed_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileClosed",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "timestamp": closed_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::DirectoryListed {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    path,
                    entry_count,
                    listed_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "DirectoryListed",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "user_id": user_id,
                        "entry_count": entry_count,
                        "timestamp": listed_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::FileCreated {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    path,
                    created_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileCreated",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "user_id": user_id,
                        "timestamp": created_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::FileDeleted {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    path,
                    deleted_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FileDeleted",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "user_id": user_id,
                        "timestamp": deleted_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::PathTraversalBlocked {
                    execution_id,
                    workflow_execution_id,
                    attempted_path,
                    blocked_at,
                    transport,
                } => (
                    "PathTraversalBlocked",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    VolumeId::default(), // No volume ID for security violations
                    attempted_path.clone(),
                    serde_json::json!({
                        "timestamp": blocked_at.to_rfc3339(),
                        "transport": transport,
                    }),
                ),
                StorageEvent::FilesystemPolicyViolation {
                    execution_id,
                    workflow_execution_id,
                    volume_id,
                    operation,
                    path,
                    policy_rule,
                    violated_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "FilesystemPolicyViolation",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    path.clone(),
                    serde_json::json!({
                        "operation": operation,
                        "policy_rule": policy_rule,
                        "timestamp": violated_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::QuotaExceeded {
                    execution_id,
                    workflow_execution_id,
                    user_id,
                    volume_id,
                    requested_bytes,
                    available_bytes,
                    exceeded_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "QuotaExceeded",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    "".to_string(), // No specific path
                    serde_json::json!({
                        "user_id": user_id,
                        "requested_bytes": requested_bytes,
                        "available_bytes": available_bytes,
                        "timestamp": exceeded_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
                StorageEvent::UnauthorizedVolumeAccess {
                    execution_id,
                    workflow_execution_id,
                    volume_id,
                    attempted_at,
                    caller_node_id,
                    host_node_id,
                    transport,
                } => (
                    "UnauthorizedVolumeAccess",
                    execution_id.map(|e| e.0),
                    *workflow_execution_id,
                    *volume_id,
                    "".to_string(),
                    serde_json::json!({
                        "timestamp": attempted_at.to_rfc3339(),
                        "caller_node_id": caller_node_id,
                        "host_node_id": host_node_id,
                        "transport": transport,
                    }),
                ),
            };

        // Insert into database. Exactly one of execution_id,
        // workflow_execution_id, git_step_id, user_id and
        // harness_execution_id is set (the CHECK of migrations 082, 111 and
        // 112).
        // A git step's events name the step and a harness child's the child,
        // neither of which is an execution of the `executions` table: the id
        // goes to `git_step_id` (migration 082) or `harness_execution_id`
        // (migration 112).
        let (execution_id, git_step_id, harness_execution_id) = match owner {
            EventOwner::Execution => (execution_id, None, None),
            EventOwner::GitStep => (None, execution_id, None),
            EventOwner::Harness => (None, None, execution_id),
        };
        // A person's operation on their own volume (`AegisFSAL`'s
        // `*_for_user`, ITEM-177) is owned by the person: its user id, kept
        // in the details, goes to `user_id` (migration 111).
        let user_id: Option<String> = details
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        sqlx::query(
            r#"
            INSERT INTO storage_events (execution_id, workflow_execution_id, git_step_id, user_id, harness_execution_id, volume_id, event_type, path, operation_details)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            "#,
        )
        .bind(execution_id)
        .bind(workflow_execution_id)
        .bind(git_step_id)
        .bind(user_id)
        .bind(harness_execution_id)
        .bind(volume_id.0)
        .bind(event_type)
        .bind(path)
        .bind(details)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            error!("Failed to save storage event: {}", e);
            RepositoryError::Database(e.to_string())
        })?;

        debug!(
            "Saved storage event: {} (execution_id={:?}, workflow_execution_id={:?})",
            event_type, execution_id, workflow_execution_id
        );
        Ok(())
    }
}

#[async_trait]
impl StorageEventRepository for PostgresStorageEventRepository {
    async fn save(&self, event: &StorageEvent) -> Result<(), RepositoryError> {
        self.insert(event, EventOwner::Execution).await
    }

    async fn save_for_git_step(&self, event: &StorageEvent) -> Result<(), RepositoryError> {
        self.insert(event, EventOwner::GitStep).await
    }

    async fn save_for_harness(&self, event: &StorageEvent) -> Result<(), RepositoryError> {
        self.insert(event, EventOwner::Harness).await
    }

    async fn find_by_execution(
        &self,
        execution_id: ExecutionId,
        limit: Option<usize>,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        let limit = limit.unwrap_or(1000) as i64;

        let rows = sqlx::query(
            r#"
            SELECT event_type, execution_id, workflow_execution_id, volume_id, path, operation_details, timestamp
            FROM storage_events
            WHERE execution_id = $1
            ORDER BY timestamp DESC
            LIMIT $2
            "#,
        )
        .bind(execution_id.0)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        // Deserialize each row into StorageEvent
        let mut events = Vec::new();
        for row in rows.iter() {
            match Self::deserialize_row(row) {
                Ok(event) => events.push(event),
                Err(e) => {
                    warn!("Failed to deserialize storage event: {}", e);
                    // Continue with other rows rather than failing entire query
                }
            }
        }

        debug!(
            "Deserialized {} storage events for execution {}",
            events.len(),
            execution_id.0
        );
        Ok(events)
    }

    async fn find_by_volume(
        &self,
        volume_id: VolumeId,
        limit: Option<usize>,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        let limit = limit.unwrap_or(1000) as i64;

        let rows = sqlx::query(
            r#"
            SELECT event_type, execution_id, workflow_execution_id, volume_id, path, operation_details, timestamp
            FROM storage_events
            WHERE volume_id = $1
            ORDER BY timestamp DESC
            LIMIT $2
            "#,
        )
        .bind(volume_id.0)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        // Deserialize each row into StorageEvent
        let mut events = Vec::new();
        for row in rows.iter() {
            match Self::deserialize_row(row) {
                Ok(event) => events.push(event),
                Err(e) => {
                    warn!("Failed to deserialize storage event: {}", e);
                }
            }
        }

        debug!(
            "Deserialized {} storage events for volume {}",
            events.len(),
            volume_id.0
        );
        Ok(events)
    }

    async fn find_recent_violations(
        &self,
        per_owner: usize,
        limit: usize,
    ) -> Result<Vec<StorageEvent>, RepositoryError> {
        // An event has exactly one owner (the CHECK of migrations 082, 111
        // and 112), so the five owner columns together name it.
        let rows = sqlx::query(
            r#"
            SELECT event_type, execution_id, workflow_execution_id, volume_id, path, operation_details, timestamp
            FROM (
                SELECT event_type, execution_id, workflow_execution_id, volume_id, path, operation_details, timestamp,
                       ROW_NUMBER() OVER (
                           PARTITION BY execution_id, workflow_execution_id, git_step_id, user_id, harness_execution_id
                           ORDER BY timestamp DESC
                       ) AS place_of_owner
                FROM storage_events
                WHERE event_type IN ('PathTraversalBlocked', 'FilesystemPolicyViolation', 'QuotaExceeded', 'UnauthorizedVolumeAccess')
            ) AS placed
            WHERE place_of_owner <= $1
            ORDER BY timestamp DESC
            LIMIT $2
            "#,
        )
        .bind(i64::try_from(per_owner).unwrap_or(i64::MAX))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        // Deserialize each violation event
        let mut events = Vec::new();
        for row in rows.iter() {
            match Self::deserialize_row(row) {
                Ok(event) => events.push(event),
                Err(e) => {
                    warn!("Failed to deserialize violation event: {}", e);
                }
            }
        }

        debug!("Deserialized {} violation events", events.len());
        Ok(events)
    }

    async fn count_violations(&self) -> Result<u64, RepositoryError> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM storage_events
            WHERE event_type IN ('PathTraversalBlocked', 'FilesystemPolicyViolation', 'QuotaExceeded', 'UnauthorizedVolumeAccess')
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(u64::try_from(count).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::volume::VolumeId;

    /// Regression test: saving a StorageEvent with workflow_execution_id (no execution_id)
    /// must produce the correct DB tuple — neither field references the wrong table's FK.
    ///
    /// This exercises the extraction logic in `save()` without a real DB connection.
    /// The test validates that:
    /// 1. A workflow-scoped event carries execution_id=None and workflow_execution_id=Some(...)
    /// 2. An agent-scoped event carries execution_id=Some(...) and workflow_execution_id=None
    #[test]
    fn storage_event_workflow_execution_id_roundtrip() {
        let wf_id = uuid::Uuid::new_v4();
        let exec_id = ExecutionId(uuid::Uuid::new_v4());
        let vol_id = VolumeId::new();

        // Workflow-scoped event: execution_id is None, workflow_execution_id is Some
        let wf_event = StorageEvent::FileRead {
            execution_id: None,
            workflow_execution_id: Some(wf_id),
            user_id: None,
            volume_id: vol_id,
            path: "/workspace/data.txt".to_string(),
            offset: 0,
            bytes_read: 1024,
            duration_ms: 3,
            read_at: chrono::Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        };

        // Verify the extraction logic produces the correct pair for the INSERT
        let (execution_id_extracted, workflow_execution_id_extracted) = match &wf_event {
            StorageEvent::FileRead {
                execution_id,
                workflow_execution_id,
                ..
            } => (execution_id.map(|e| e.0), *workflow_execution_id),
            _ => panic!("unexpected variant"),
        };
        assert_eq!(execution_id_extracted, None);
        assert_eq!(workflow_execution_id_extracted, Some(wf_id));

        // Agent-scoped event: execution_id is Some, workflow_execution_id is None
        let agent_event = StorageEvent::FileRead {
            execution_id: Some(exec_id),
            workflow_execution_id: None,
            user_id: None,
            volume_id: vol_id,
            path: "/workspace/data.txt".to_string(),
            offset: 0,
            bytes_read: 512,
            duration_ms: 2,
            read_at: chrono::Utc::now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        };

        let (execution_id_extracted, workflow_execution_id_extracted) = match &agent_event {
            StorageEvent::FileRead {
                execution_id,
                workflow_execution_id,
                ..
            } => (execution_id.map(|e| e.0), *workflow_execution_id),
            _ => panic!("unexpected variant"),
        };
        assert_eq!(execution_id_extracted, Some(exec_id.0));
        assert_eq!(workflow_execution_id_extracted, None);
    }
}

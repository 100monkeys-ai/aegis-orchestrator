// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Harness children in PostgreSQL (AEGIS ADR-172 D1)
//!
//! One row of `harness_executions` (migration 112) a child. A child ends
//! once: the end is written only over a running row, so the first end
//! stands. A node without a database keeps its children in process
//! ([`InMemoryHarnessRepository`]).

use std::collections::HashMap;

use async_trait::async_trait;
use parking_lot::RwLock;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;
use uuid::Uuid;

use crate::domain::harness::{
    HarnessExecution, HarnessExecutionId, HarnessOutcome, HarnessRepository, HarnessState,
};
use crate::domain::repository::RepositoryError;
use crate::domain::runtime::RunEndpoint;
use crate::domain::shared_kernel::{TenantId, VolumeId};

const COLUMNS: &str = "id, tenant_id, parent, root_person, root_run, security_context_name, \
     profile, image, task, working_volume_id, node_id, endpoint, state, exit_code, error, usage, \
     started_at, ended_at";

fn corrupt(what: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a stored harness child's {what} is malformed"))
}

fn from_row(row: &PgRow) -> Result<HarnessExecution, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let state: String = row.try_get("state")?;
    let endpoint: Option<serde_json::Value> = row.try_get("endpoint")?;
    Ok(HarnessExecution {
        id: HarnessExecutionId(row.try_get("id")?),
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        parent: serde_json::from_value(row.try_get("parent")?)?,
        root_person: row.try_get("root_person")?,
        root_run: row.try_get("root_run")?,
        security_context_name: row.try_get("security_context_name")?,
        profile: serde_json::from_value(row.try_get("profile")?)?,
        image: row.try_get("image")?,
        task: row.try_get("task")?,
        working_volume_id: VolumeId(row.try_get::<Uuid, _>("working_volume_id")?),
        node_id: row.try_get("node_id")?,
        endpoint: endpoint.map(serde_json::from_value).transpose()?,
        state: HarnessState::parse(&state).ok_or_else(|| corrupt("state"))?,
        exit_code: row.try_get("exit_code")?,
        error: row.try_get("error")?,
        usage: serde_json::from_value(row.try_get("usage")?)?,
        started_at: row.try_get("started_at")?,
        ended_at: row.try_get("ended_at")?,
    })
}

pub struct PostgresHarnessRepository {
    pool: PgPool,
}

impl PostgresHarnessRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl HarnessRepository for PostgresHarnessRepository {
    async fn insert(&self, harness: &HarnessExecution) -> Result<(), RepositoryError> {
        sqlx::query(&format!(
            "INSERT INTO harness_executions ({COLUMNS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
             $18)"
        ))
        .bind(harness.id.0)
        .bind(harness.tenant_id.as_str())
        .bind(serde_json::to_value(&harness.parent)?)
        .bind(&harness.root_person)
        .bind(harness.root_run)
        .bind(&harness.security_context_name)
        .bind(serde_json::to_value(&harness.profile)?)
        .bind(&harness.image)
        .bind(&harness.task)
        .bind(harness.working_volume_id.0)
        .bind(&harness.node_id)
        .bind(
            harness
                .endpoint
                .as_ref()
                .map(serde_json::to_value)
                .transpose()?,
        )
        .bind(harness.state.as_str())
        .bind(harness.exit_code)
        .bind(&harness.error)
        .bind(serde_json::to_value(harness.usage)?)
        .bind(harness.started_at)
        .bind(harness.ended_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn find(
        &self,
        tenant_id: &TenantId,
        id: HarnessExecutionId,
    ) -> Result<Option<HarnessExecution>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM harness_executions WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant_id.as_str())
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(from_row)
        .transpose()
    }

    async fn set_endpoint(
        &self,
        id: HarnessExecutionId,
        endpoint: &RunEndpoint,
    ) -> Result<(), RepositoryError> {
        sqlx::query("UPDATE harness_executions SET endpoint = $2 WHERE id = $1")
            .bind(id.0)
            .bind(serde_json::to_value(endpoint)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn end(
        &self,
        id: HarnessExecutionId,
        outcome: &HarnessOutcome,
    ) -> Result<bool, RepositoryError> {
        let ended = sqlx::query(
            "UPDATE harness_executions \
             SET state = $2, exit_code = $3, error = $4, usage = $5, ended_at = $6 \
             WHERE id = $1 AND state = 'running'",
        )
        .bind(id.0)
        .bind(outcome.state.as_str())
        .bind(outcome.exit_code)
        .bind(&outcome.error)
        .bind(serde_json::to_value(outcome.usage)?)
        .bind(outcome.ended_at)
        .execute(&self.pool)
        .await?;
        Ok(ended.rows_affected() == 1)
    }

    async fn running_on(&self, node_id: &str) -> Result<Vec<HarnessExecution>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM harness_executions \
             WHERE node_id = $1 AND state = 'running' ORDER BY started_at"
        ))
        .bind(node_id)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(from_row)
        .collect()
    }
}

/// The harness children of a node without a database.
#[derive(Default)]
pub struct InMemoryHarnessRepository {
    harnesses: RwLock<HashMap<HarnessExecutionId, HarnessExecution>>,
}

impl InMemoryHarnessRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl HarnessRepository for InMemoryHarnessRepository {
    async fn insert(&self, harness: &HarnessExecution) -> Result<(), RepositoryError> {
        self.harnesses.write().insert(harness.id, harness.clone());
        Ok(())
    }

    async fn find(
        &self,
        tenant_id: &TenantId,
        id: HarnessExecutionId,
    ) -> Result<Option<HarnessExecution>, RepositoryError> {
        Ok(self
            .harnesses
            .read()
            .get(&id)
            .filter(|harness| harness.tenant_id == *tenant_id)
            .cloned())
    }

    async fn set_endpoint(
        &self,
        id: HarnessExecutionId,
        endpoint: &RunEndpoint,
    ) -> Result<(), RepositoryError> {
        if let Some(harness) = self.harnesses.write().get_mut(&id) {
            harness.endpoint = Some(endpoint.clone());
        }
        Ok(())
    }

    async fn end(
        &self,
        id: HarnessExecutionId,
        outcome: &HarnessOutcome,
    ) -> Result<bool, RepositoryError> {
        Ok(self
            .harnesses
            .write()
            .get_mut(&id)
            .is_some_and(|harness| harness.end(outcome)))
    }

    async fn running_on(&self, node_id: &str) -> Result<Vec<HarnessExecution>, RepositoryError> {
        let mut running: Vec<HarnessExecution> = self
            .harnesses
            .read()
            .values()
            .filter(|h| h.node_id == node_id && h.state == HarnessState::Running)
            .cloned()
            .collect();
        running.sort_by_key(|h| h.started_at);
        Ok(running)
    }
}

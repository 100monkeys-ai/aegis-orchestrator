// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Keeps a run on record while it starts (zaru ITEM-2054): `pending` with
//! what its start is doing, then running, or failed with the reason.

use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
use crate::domain::run_start::{RunStarts, StartPhase, StartSaid};
use crate::domain::run_tree::RunTrees;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::WorkflowExecution;
use chrono::{DateTime, Utc};
use serde_json::json;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

/// How often a start looks whether it has something new to tell.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How often it tells the same again, to show that its server is alive.
const TELL_AGAIN: Duration = Duration::from_secs(30);
/// After how many silent minutes a start's server counts as gone.
const LOST_AFTER_MINUTES: i64 = 5;
/// Where the failure of a start stands in the run's events: before every
/// event of the engine, whose numbers begin above it.
const BEFORE_EVERY_EVENT: i64 = -1;

const CUT_OFF: &str = "The start of this run was cut off. Start it again.";
const SERVER_GONE: &str = "The AEGIS server that was starting this run stopped. Start it again.";

/// A run whose start is under way. Dropped before [`Self::begun`] or
/// [`Self::failed`], it leaves the run failed.
pub struct Starting {
    starts: Arc<dyn RunStarts>,
    runs: Arc<dyn WorkflowExecutionRepository>,
    tenant_id: TenantId,
    run: ExecutionId,
    attempt: Uuid,
    accepted_at: DateTime<Utc>,
    now: Arc<Mutex<(StartPhase, DateTime<Utc>)>>,
    telling: JoinHandle<()>,
    settled: bool,
}

impl Starting {
    /// Put `run` on record as pending. `trees` says how far the copy of its
    /// files is.
    pub async fn begin(
        starts: Arc<dyn RunStarts>,
        runs: Arc<dyn WorkflowExecutionRepository>,
        trees: Option<Arc<dyn RunTrees>>,
        tenant_id: TenantId,
        mut run: WorkflowExecution,
    ) -> Result<Self, RepositoryError> {
        run.status = ExecutionStatus::Pending;
        let attempt = Uuid::new_v4();
        let said = StartSaid {
            phase: StartPhase::Accepted,
            since: run.started_at,
            files: None,
        };
        starts.begin(&tenant_id, run.id.0, attempt, &said).await?;
        if let Err(error) = runs.save_for_tenant(&tenant_id, &run).await {
            // The next sweep forgets it if this does not.
            let _ = starts.end(run.id.0, attempt).await;
            return Err(error);
        }
        let now = Arc::new(Mutex::new((said.phase, said.since)));
        let telling = tokio::spawn(tell(
            starts.clone(),
            trees,
            run.id.0,
            attempt,
            now.clone(),
            said,
        ));
        Ok(Self {
            starts,
            runs,
            tenant_id,
            run: run.id,
            attempt,
            accepted_at: run.started_at,
            now,
            telling,
            settled: false,
        })
    }

    pub fn accepted_at(&self) -> DateTime<Utc> {
        self.accepted_at
    }

    /// The start does `phase` from now on.
    pub fn enter(&self, phase: StartPhase) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = (phase, Utc::now());
    }

    /// Whether the run was ended while it was starting: cancelled, or failed
    /// by a server that took this one for gone.
    pub async fn over(&self) -> bool {
        matches!(
            self.runs
                .find_by_id_for_tenant(&self.tenant_id, self.run)
                .await,
            Ok(Some(run)) if run.status != ExecutionStatus::Pending
        )
    }

    /// The start is over and the run's record is its own again.
    pub async fn begun(&mut self) {
        if self.settle() {
            if let Err(error) = self.starts.end(self.run.0, self.attempt).await {
                tracing::warn!(execution_id = %self.run, %error, "A run's start was not forgotten");
            }
        }
    }

    /// Leave the run failed with `error`, unless its start is no longer this
    /// one, has begun, or the run has ended.
    pub async fn failed(&mut self, error: &str) {
        if self.settle() {
            fail_start(
                self.starts.as_ref(),
                self.runs.as_ref(),
                &self.tenant_id,
                self.run,
                self.attempt,
                error,
            )
            .await;
        }
    }

    /// Stop telling. False when that was done before.
    fn settle(&mut self) -> bool {
        self.telling.abort();
        !std::mem::replace(&mut self.settled, true)
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        if !self.settle() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (starts, runs) = (self.starts.clone(), self.runs.clone());
        let (tenant_id, run, attempt) = (self.tenant_id.clone(), self.run, self.attempt);
        handle.spawn(async move {
            fail_start(
                starts.as_ref(),
                runs.as_ref(),
                &tenant_id,
                run,
                attempt,
                CUT_OFF,
            )
            .await;
        });
    }
}

/// Tell `starts` what the start does whenever that changes, and that it is
/// alive when it does not, until the start is no longer `attempt`'s.
async fn tell(
    starts: Arc<dyn RunStarts>,
    trees: Option<Arc<dyn RunTrees>>,
    run: Uuid,
    attempt: Uuid,
    now: Arc<Mutex<(StartPhase, DateTime<Utc>)>>,
    mut told: StartSaid,
) {
    let mut told_at = Instant::now();
    loop {
        let (phase, since) = *now.lock().unwrap_or_else(PoisonError::into_inner);
        let files = match (phase, &trees) {
            (StartPhase::CopyingFiles, Some(trees)) => trees.copied_files(run),
            _ => None,
        };
        let said = StartSaid {
            phase,
            since,
            files,
        };
        if said != told || told_at.elapsed() >= TELL_AGAIN {
            match starts.tell(run, attempt, &said).await {
                Ok(true) => (told, told_at) = (said, Instant::now()),
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!(execution_id = %run, %error, "What a run's start does was not kept")
                }
            }
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

async fn fail_start(
    starts: &dyn RunStarts,
    runs: &dyn WorkflowExecutionRepository,
    tenant_id: &TenantId,
    run: ExecutionId,
    attempt: Uuid,
    error: &str,
) {
    let failed = match starts.end(run.0, attempt).await {
        Ok(true) => fail_run(runs, tenant_id, run, error).await.map(|_| ()),
        Ok(false) => Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = failed {
        tracing::warn!(execution_id = %run, %error, "A run whose start failed is still on record as starting");
    }
}

/// Fail the run `run` with `error` if it has not ended. Answers whether it
/// did.
async fn fail_run(
    runs: &dyn WorkflowExecutionRepository,
    tenant_id: &TenantId,
    run: ExecutionId,
    error: &str,
) -> Result<bool, RepositoryError> {
    let Some(mut record) = runs.find_by_id_for_tenant(tenant_id, run).await? else {
        return Ok(false);
    };
    if !matches!(
        record.status,
        ExecutionStatus::Pending | ExecutionStatus::Running
    ) {
        return Ok(false);
    }
    let now = Utc::now();
    record.status = ExecutionStatus::Failed;
    record.last_transition_at = now;
    // The run may have ended since its record was read: its first end stays.
    if !runs.save_end(tenant_id, &record).await? {
        return Ok(false);
    }
    runs.append_event(
        run,
        BEFORE_EVERY_EVENT,
        "WorkflowExecutionFailed".to_string(),
        json!({ "error": error, "timestamp": now.to_rfc3339() }),
        None,
    )
    .await?;
    Ok(true)
}

/// Fail each run that was still starting on a server that has been silent
/// for some minutes at `now`. Answers how many.
pub async fn end_lost_starts(
    starts: &dyn RunStarts,
    runs: &dyn WorkflowExecutionRepository,
    now: DateTime<Utc>,
) -> Result<usize, RepositoryError> {
    let before = now - chrono::Duration::minutes(LOST_AFTER_MINUTES);
    let mut ended = 0;
    for (tenant_id, run) in starts.take_silent(before).await? {
        let run = ExecutionId(run);
        let pending = runs
            .find_by_id_for_tenant(&tenant_id, run)
            .await?
            .is_some_and(|record| record.status == ExecutionStatus::Pending);
        // A run that reached the engine is the engine's to end.
        if pending && fail_run(runs, &tenant_id, run, SERVER_GONE).await? {
            ended += 1;
        }
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::complete_workflow_execution::tests::{
        seed_execution, EndedAfterTheRead,
    };
    use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

    /// A cancel ended the run while the failure of its start was on the way:
    /// the record keeps the cancel, and the failure is not put among the
    /// run's events.
    #[tokio::test]
    async fn a_failed_start_that_arrives_after_a_cancel_leaves_the_cancel_on_the_record() {
        let runs = EndedAfterTheRead {
            inner: InMemoryWorkflowExecutionRepository::new(),
            other_end: Mutex::new(Some(ExecutionStatus::Cancelled)),
            fails_at: Mutex::default(),
        };
        let tenant_id = TenantId::consumer();
        let run = seed_execution(&runs.inner, &tenant_id, "start-fails-late").await;

        let failed = fail_run(&runs, &tenant_id, run, "the start failed")
            .await
            .unwrap();

        assert!(!failed, "the run had ended: this call did not end it");
        let stands = runs
            .inner
            .find_by_id_for_tenant(&tenant_id, run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stands.status, ExecutionStatus::Cancelled);
        let events = runs.inner.find_events_by_execution(run, 10, 0).await;
        assert!(events.unwrap().is_empty(), "no failure among its events");
    }
}

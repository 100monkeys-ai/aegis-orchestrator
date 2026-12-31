// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Runs their workflow engine ended without a word
//!
//! A run says itself that it ended, and its record follows. A run the engine
//! ends (at the limit of its history, by its time limit, or because an
//! operator terminated it) runs no more code, so it says nothing: its record
//! would stay unfinished, and the room its steps hold on servers, or the edge
//! host it is on, would stay taken. So it would for a run whose last word was
//! lost on its way. This duty asks the engine about every running run that
//! stands still, and every unfinished one that holds room or whose steps
//! stopped asking for it, and ends the record of one the engine no longer
//! runs. What a run's end gives back is given back by that.
//!
//! The record ends as the engine closed the run: a run that completed while
//! its last word was lost is completed on record, never failed (zaru
//! ITEM-2062). Only a run the engine does not know at all is failed with a
//! sentence that says nothing told how it ended.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::domain::execution::ExecutionId;
use crate::infrastructure::temporal_event_listener::TemporalEventListener;

/// How often the engine is asked. A run is ended when it was gone in two
/// passes that follow each other, so its own last word has this long to arrive.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// How long the engine has to answer for one run.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// The running runs that have not moved for a while, and the unfinished ones
/// whose steps hold room on a server, or wait for it and have stopped asking.
#[async_trait]
pub trait UnfinishedRuns: Send + Sync {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>>;
}

/// How the workflow engine closed a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineClose {
    Completed,
    Failed,
    Cancelled,
    /// The engine stopped the run at its time limit.
    TimedOut,
    /// Somebody stopped the run in the engine itself.
    Terminated,
}

/// The end of a run as the workflow engine holds it: how it closed, why, and
/// what the run ended with where the engine kept that.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineEnd {
    pub close: EngineClose,
    pub reason: Option<String>,
    pub final_blackboard: Option<serde_json::Value>,
    pub final_output: Option<serde_json::Value>,
}

/// What the workflow engine holds of a run.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineRun {
    /// The engine still runs it.
    Open,
    /// The engine closed it, and says how.
    Ended(EngineEnd),
    /// The engine has no run by that id.
    Unknown,
}

/// What the workflow engine holds of a run. An engine that cannot say, or
/// whose answer does not say how a closed run ended, is an error, never a run
/// that is gone.
#[async_trait]
pub trait EngineRuns: Send + Sync {
    async fn run(&self, run: ExecutionId) -> anyhow::Result<EngineRun>;
}

pub struct EndedRuns {
    runs: Arc<dyn UnfinishedRuns>,
    engine: Arc<dyn EngineRuns>,
    records: Arc<TemporalEventListener>,
    /// The runs that were gone in the last pass.
    gone: Mutex<HashSet<Uuid>>,
    /// The runs whose end answered an error. It may have been written, and
    /// such a run is unfinished no more: the next pass tells its end.
    untold: Mutex<HashSet<Uuid>>,
}

impl EndedRuns {
    pub fn new(
        runs: Arc<dyn UnfinishedRuns>,
        engine: Arc<dyn EngineRuns>,
        records: Arc<TemporalEventListener>,
    ) -> Self {
        Self {
            runs,
            engine,
            records,
            gone: Mutex::default(),
            untold: Mutex::default(),
        }
    }

    pub async fn sweep(&self) {
        let untold = std::mem::take(&mut *self.untold.lock());
        for run in untold {
            if let Err(e) = self.records.tell_end_again(ExecutionId(run)).await {
                tracing::warn!(execution_id = %run, error = %e, "whether the end of this run was written could not be read");
                self.untold.lock().insert(run);
            }
        }
        let runs = match self.runs.unfinished().await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(error = %e, "the unfinished runs could not be read");
                return;
            }
        };
        let before = std::mem::take(&mut *self.gone.lock());
        let mut gone = HashSet::new();
        for run in runs {
            let asked = self.engine.run(ExecutionId(run));
            let Ok(answer) = tokio::time::timeout(ANSWER_WITHIN, asked).await else {
                // The other runs would wait as long, each for nothing.
                tracing::warn!(execution_id = %run, "the workflow engine does not answer; its runs are asked for in the next pass");
                break;
            };
            let ended = match answer {
                Ok(EngineRun::Open) => continue,
                Err(e) => {
                    tracing::warn!(execution_id = %run, error = %e, "the workflow engine did not say whether it runs this run, or how it ended");
                    continue;
                }
                Ok(_) if !before.contains(&run) => {
                    gone.insert(run);
                    continue;
                }
                Ok(EngineRun::Unknown) => self.records.end_without_engine(ExecutionId(run)).await,
                Ok(EngineRun::Ended(end)) => {
                    self.records
                        .end_as_engine_closed(ExecutionId(run), &end)
                        .await
                }
            };
            match ended {
                Ok(true) => {
                    tracing::warn!(execution_id = %run, "the workflow engine no longer runs this run; its record was ended");
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(execution_id = %run, error = %e, "a run the workflow engine no longer runs could not be ended");
                    gone.insert(run);
                    self.untold.lock().insert(run);
                }
            }
        }
        *self.gone.lock() = gone;
    }
}

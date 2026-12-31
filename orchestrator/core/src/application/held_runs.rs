// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What a node holds for runs that have ended
//!
//! A node frees what a run holds on it when it hears the run's end. Events
//! are delivered at most once, so an end can go unheard. Each node therefore
//! compares, every [`COMPARE_EVERY`], what it holds with the runs' records
//! (AEGIS ADR-152 D3), and frees what belongs to runs that have ended.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

/// How often a node compares. A run's holdings are freed when two passes
/// that follow each other found it ended, so what is still finishing here
/// has this long to do so.
pub const COMPARE_EVERY: Duration = Duration::from_secs(60);

/// The records of runs. A store that cannot say is an error, never a run
/// that has ended.
#[async_trait]
pub trait RunRecords: Send + Sync {
    /// Those of `runs` on record as ended. A run that goes on is not among
    /// them, nor is one with no record: it may be starting.
    async fn ended(&self, runs: &[Uuid]) -> anyhow::Result<Vec<Uuid>>;
}

/// Something this process holds for runs.
#[async_trait]
pub trait HeldByRuns: Send + Sync {
    /// What it is, for the log.
    fn what(&self) -> &'static str;

    /// The runs it is held for now.
    async fn runs(&self) -> Vec<Uuid>;

    /// Free what is held for `run`; nothing when that is nothing any more.
    async fn free(&self, run: Uuid);
}

pub struct HeldRuns {
    records: Arc<dyn RunRecords>,
    held: Arc<dyn HeldByRuns>,
    /// The runs the last pass found ended.
    ended: Mutex<HashSet<Uuid>>,
}

impl HeldRuns {
    pub fn new(records: Arc<dyn RunRecords>, held: Arc<dyn HeldByRuns>) -> Self {
        Self {
            records,
            held,
            ended: Mutex::default(),
        }
    }

    pub async fn pass(&self) {
        let before = std::mem::take(&mut *self.ended.lock());
        let runs = self.held.runs().await;
        if runs.is_empty() {
            return;
        }
        let ended = match self.records.ended(&runs).await {
            Ok(ended) => ended,
            Err(e) => {
                tracing::warn!(held = self.held.what(), error = %e, "the records of the runs this node holds something for could not be read");
                return;
            }
        };
        let mut found = HashSet::new();
        for run in ended {
            if !runs.contains(&run) {
                continue;
            }
            if before.contains(&run) {
                tracing::info!(execution_id = %run, held = self.held.what(), "a run ended unheard; what it held here is freed");
                self.held.free(run).await;
            } else {
                found.insert(run);
            }
        }
        *self.ended.lock() = found;
    }

    /// Compare every [`COMPARE_EVERY`] for as long as the process runs.
    pub fn compare_periodically(self) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(COMPARE_EVERY).await;
                self.pass().await;
            }
        });
    }
}

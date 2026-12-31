// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Execution event receipts (AEGIS ADR-170 D2)
//!
//! The temporal worker numbers each run's events from 1 with no gaps, and
//! retries an event until the orchestrator answers it. A receipt makes each
//! (execution, sequence) apply once and in order: an event is claimed before
//! it is applied, only when the event before it has been applied, and marked
//! applied after. The end of a run is the exception: an event the worker gave
//! up on would keep it out for good, and the run would stand as running. So
//! the end is applied past the events that are missing and names them
//! ([`MissingEvents`]), and once it is applied the run is over: what comes
//! late is applied without waiting for the event before it (zaru ITEM-2062).
//! A step's output chunks come from the step's activity, not
//! the workflow, and are received once per (state visit, step, attempt,
//! sequence).

use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What a claim on (execution, sequence) found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// This caller applies the event.
    Claimed,
    /// The event was applied already: a repeat.
    Applied,
    /// Another caller is applying it now.
    InFlight,
    /// The event before it has not been applied, and the run has not ended.
    Ahead,
}

/// Events of a run, from `first` to `last`, that had not been applied when
/// its end was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingEvents {
    pub first: i64,
    pub last: i64,
}

impl std::fmt::Display for MissingEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { first, last } = self;
        if first == last {
            write!(f, "event {first}")
        } else {
            write!(f, "events {first} to {last}")
        }
    }
}

/// Which stream of a step a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A chunk of a running step's output, at most 64 KiB (ADR-050 Update E5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    pub state_name: String,
    /// The state's visit, from 1.
    pub visit: u32,
    pub step_name: String,
    /// The step's attempt within the visit, from 1.
    pub attempt: u32,
    pub stream: OutputStream,
    /// Per (visit, step, attempt), from 1, across both streams.
    pub sequence: u64,
    /// Raw bytes: a chunk boundary may split a UTF-8 character.
    pub data: Vec<u8>,
}

#[async_trait]
pub trait ExecutionEventReceipts: Send + Sync {
    /// Claim `sequence` of `execution`, when the event before it has been
    /// applied, or one after it: only an end is applied ahead of others. A
    /// claim left unapplied for longer than `stale_after` (its caller died
    /// mid-apply) is taken over.
    async fn claim(
        &self,
        execution: ExecutionId,
        sequence: i64,
        stale_after: Duration,
    ) -> Result<Claim, RepositoryError>;

    /// [`Self::claim`] for the event that ends the run, which waits for no
    /// other: never [`Claim::Ahead`].
    async fn claim_end(
        &self,
        execution: ExecutionId,
        sequence: i64,
        stale_after: Duration,
    ) -> Result<Claim, RepositoryError>;

    /// The events before `sequence` that have not been applied, in order.
    async fn missing_before(
        &self,
        execution: ExecutionId,
        sequence: i64,
    ) -> Result<Vec<MissingEvents>, RepositoryError>;

    /// The claimed event was applied.
    async fn applied(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError>;

    /// The claimed event was not applied: give the sequence back.
    async fn release(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError>;

    /// Receive `chunk` of `execution`: true the first time.
    async fn receive_output(
        &self,
        execution: ExecutionId,
        chunk: &OutputChunk,
    ) -> Result<bool, RepositoryError>;
}

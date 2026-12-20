// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Execution event receipts (AEGIS ADR-170 D2)
//!
//! The temporal worker numbers each run's events from 1 with no gaps, and
//! retries an event until the orchestrator answers it. A receipt makes each
//! (execution, sequence) apply once and in order: an event is claimed before
//! it is applied, only when the event before it has been applied, and marked
//! applied after. A step's output chunks come from the step's activity, not
//! the workflow, and are received once per (state visit, step, attempt,
//! sequence).

use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use async_trait::async_trait;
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
    /// The event before it has not been applied.
    Ahead,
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
    /// Claim `sequence` of `execution`. A claim left unapplied for longer
    /// than `stale_after` (its caller died mid-apply) is taken over.
    async fn claim(
        &self,
        execution: ExecutionId,
        sequence: i64,
        stale_after: Duration,
    ) -> Result<Claim, RepositoryError>;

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

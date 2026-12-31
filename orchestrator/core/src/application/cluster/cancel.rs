// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A cancel reaches the node that owns the execution (ADR-152 D5.4)
//!
//! A cancel may arrive at any node. The node that receives it records it on
//! the execution (`cancel_requested_at`) and, when another node owns the
//! run, forwards it there over the cluster's private network
//! (`CancelExecution`, a SEAL node envelope in mutual TLS), where the
//! owner's supervisor stops the container. An owner the forward does not
//! reach still reads the recorded request while the run is live and stops
//! it, so a lost or blocked forward delays a cancel, never loses it.

use async_trait::async_trait;

use crate::domain::cluster::NodeId;
use crate::domain::execution::ExecutionId;
use crate::domain::tenant::TenantId;

/// A cancel ended the run `execution_id`, but not every unfinished run below
/// it: those in `left` could not be cancelled, or, when `left` is empty, the
/// runs below could not be read. Asking for the cancel again tries the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftBelow {
    pub execution_id: ExecutionId,
    pub left: Vec<ExecutionId>,
}

/// The most runs a [`LeftBelow`] names in its sentence.
const MOST_NAMED: usize = 10;

impl LeftBelow {
    /// The runs in `left`, for a sentence: the first few by name, and how
    /// many more there are.
    pub fn named(&self) -> String {
        let named = self.left.iter().take(MOST_NAMED);
        let mut left: Vec<String> = named.map(ToString::to_string).collect();
        if self.left.len() > MOST_NAMED {
            left.push(format!("and {} more", self.left.len() - MOST_NAMED));
        }
        left.join(", ")
    }
}

impl std::fmt::Display for LeftBelow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.execution_id;
        if self.left.is_empty() {
            return write!(
                f,
                "Execution {id} has stopped, but the runs below it could not be read, so some may go on. Cancel it again to try them again."
            );
        }
        write!(
            f,
            "Execution {id} has stopped, but these runs below it could not be cancelled: {}. Cancel it again to try them again.",
            self.named()
        )
    }
}

impl std::error::Error for LeftBelow {}

/// The node that owns the run `execution_id` answered that it could not end
/// it: the cancel arrived, and the run's end may not be on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCouldNotEnd {
    pub execution_id: ExecutionId,
}

impl std::fmt::Display for OwnerCouldNotEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The node that runs execution {} could not end it",
            self.execution_id
        )
    }
}

impl std::error::Error for OwnerCouldNotEnd {}

/// Sends a recorded cancel to the node that owns the execution.
#[async_trait]
pub trait CancelForwarder: Send + Sync {
    /// `Ok(true)` when the owner accepted it (it owns the run and told its
    /// supervisor to stop, or the run had ended). An error that is a
    /// [`LeftBelow`] is the owner's word that the run has stopped and what is
    /// left below it; one that is an [`OwnerCouldNotEnd`] is its word that it
    /// could not end the run. After any other the owner may not have been
    /// reached.
    async fn forward(
        &self,
        owner: NodeId,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
    ) -> anyhow::Result<bool>;
}

/// The owner's side: stop a run this process supervises.
#[async_trait]
pub trait OwnedExecutionCanceller: Send + Sync {
    /// `Ok(true)` when this process supervises the run and stopped it, or
    /// the run had already ended; `Ok(false)` when it does not run here.
    async fn cancel_if_owned(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<bool>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However many runs are left, the sentence names a few and says how many
    /// more there are.
    #[test]
    fn a_long_list_of_runs_left_is_cut_with_its_count() {
        let left: Vec<ExecutionId> = (0..300).map(|_| ExecutionId::new()).collect();
        let below = |left: &[ExecutionId]| LeftBelow {
            execution_id: ExecutionId::new(),
            left: left.to_vec(),
        };

        let text = below(&left).to_string();
        assert!(text.contains(&left[0].to_string()), "{text}");
        assert!(text.contains("and 290 more"), "{text}");
        assert!(text.len() < 1000, "{} characters", text.len());

        let text = below(&left[..10]).to_string();
        assert!(text.contains(&left[9].to_string()), "{text}");
        assert!(!text.contains("more"), "{text}");
    }
}
